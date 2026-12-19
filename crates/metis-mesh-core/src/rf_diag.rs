//! RF Doctor: noise-floor statistics, the listen-before-talk floor estimator,
//! the self-noise A/B sequencer, two-way repeater link summaries, and the rule
//! engine behind the RF Doctor `.mapp`.
//!
//! Everything here is bookkeeping (no I/O) so it is host-testable. The firmware
//! feeds instantaneous-RSSI samples and switches hardware when the sequencer
//! asks; the app receives numbers and compact codes through [`RfdSnapshot`] and
//! owns every user-facing string, which keeps verdict text out of the OTA image.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::small_sort::{insertion_sort_by, insertion_sort_by_key};

use crate::meshcore::community_presets;

/// Lowest instantaneous-RSSI value accepted as a real reading.
pub const SAMPLE_MIN_DBM: i16 = -180;
/// Highest accepted reading; anything louder is an SPI/bus glitch.
pub const SAMPLE_MAX_DBM: i16 = -5;
/// Seconds of history kept by [`FloorWindow`] (one bucket per second).
pub const WINDOW_SECS: usize = 60;
/// Per-second sample cap (the firmware samples at ~20 Hz while the app is open).
pub const MAX_SAMPLES_PER_SEC: usize = 64;
/// A sample this far above its second's floor counts as channel activity.
pub const BUSY_MARGIN_DB: i16 = 6;
/// Listen-before-talk: the channel is busy when RSSI exceeds the floor by this much.
pub const LBT_MARGIN_DB: i16 = 10;
/// Market `LineGraph` canvas size (matches the Airtime graph).
pub const GRAPH_W: i32 = 264;
pub const GRAPH_H: i32 = 44;

/// True for readings inside the physically plausible window.
pub fn is_valid_sample(dbm: i16) -> bool {
    (SAMPLE_MIN_DBM..=SAMPLE_MAX_DBM).contains(&dbm)
}

/// Value at `pct` (0..=100) of an ascending slice; `None` when empty.
fn percentile(sorted: &[i16], pct: usize) -> Option<i16> {
    if sorted.is_empty() {
        return None;
    }
    let idx = (sorted.len() - 1) * pct.min(100) / 100;
    Some(sorted[idx])
}

fn sorted_copy(v: &[i16]) -> Vec<i16> {
    let mut s = v.to_vec();
    insertion_sort_by_key(&mut s, |&x| x);
    s
}

/// Median of an unsorted slice; `None` when empty.
pub fn median(v: &[i16]) -> Option<i16> {
    percentile(&sorted_copy(v), 50)
}

// ---------------------------------------------------------------------------
// Listen-before-talk floor estimator
// ---------------------------------------------------------------------------

/// Samples needed before the estimate is trusted.
const LBT_SEED_SAMPLES: u16 = 4;

/// Asymmetric moving floor for listen-before-talk: it drops quickly toward
/// quieter readings and rises slowly, so packets on the air barely move it.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoiseFloorEstimator {
    /// Floor in 1/16 dB.
    floor_x16: i32,
    samples: u16,
}

impl NoiseFloorEstimator {
    pub const fn new() -> Self {
        Self { floor_x16: 0, samples: 0 }
    }

    pub fn update(&mut self, dbm: i16) {
        if !is_valid_sample(dbm) {
            return;
        }
        let s = i32::from(dbm) * 16;
        if self.samples == 0 {
            self.floor_x16 = s;
        } else if s < self.floor_x16 {
            self.floor_x16 += (s - self.floor_x16) / 4;
        } else {
            self.floor_x16 += (s - self.floor_x16) / 64;
        }
        self.samples = self.samples.saturating_add(1);
    }

    /// Current estimate, once enough samples have been seen.
    pub fn floor_dbm(&self) -> Option<i16> {
        (self.samples >= LBT_SEED_SAMPLES).then(|| (self.floor_x16 / 16) as i16)
    }

    /// True when `dbm` sits more than `margin_db` above a trusted floor.
    pub fn is_busy(&self, dbm: i16, margin_db: i16) -> bool {
        is_valid_sample(dbm) && self.floor_dbm().is_some_and(|f| dbm > f.saturating_add(margin_db))
    }
}

// ---------------------------------------------------------------------------
// 60-second floor window
// ---------------------------------------------------------------------------

/// Rolling 60 s noise statistics in one-second buckets.
#[derive(Clone, Debug, Default)]
pub struct FloorWindow {
    cur: Vec<i16>,
    floors: Vec<i16>,
    peaks: Vec<i16>,
    busy: Vec<u8>,
}

impl FloorWindow {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.cur.clear();
        self.floors.clear();
        self.peaks.clear();
        self.busy.clear();
    }

    /// Adds one reading to the current second. Returns `false` for glitches.
    pub fn push(&mut self, dbm: i16) -> bool {
        if !is_valid_sample(dbm) {
            return false;
        }
        if self.cur.len() < MAX_SAMPLES_PER_SEC {
            self.cur.push(dbm);
        }
        true
    }

    /// Closes the current second: its floor is the 10th percentile, busy % is
    /// the share of samples more than [`BUSY_MARGIN_DB`] above that floor.
    pub fn roll_second(&mut self) {
        if self.cur.is_empty() {
            return;
        }
        let sorted = sorted_copy(&self.cur);
        let floor = percentile(&sorted, 10).unwrap_or(SAMPLE_MIN_DBM);
        let peak = *sorted.last().unwrap_or(&floor);
        let busy = sorted.iter().filter(|&&s| s > floor.saturating_add(BUSY_MARGIN_DB)).count();
        let busy_pct = (busy * 100 / sorted.len()) as u8;
        if self.floors.len() >= WINDOW_SECS {
            self.floors.remove(0);
            self.peaks.remove(0);
            self.busy.remove(0);
        }
        self.floors.push(floor);
        self.peaks.push(peak);
        self.busy.push(busy_pct);
        self.cur.clear();
    }

    /// Seconds of history currently held.
    pub fn seconds(&self) -> usize {
        self.floors.len()
    }

    /// Median of the per-second floors.
    pub fn floor_dbm(&self) -> Option<i16> {
        median(&self.floors)
    }

    /// Loudest reading in the window.
    pub fn peak_dbm(&self) -> Option<i16> {
        self.peaks.iter().copied().max()
    }

    /// Average channel-activity percentage across the window.
    pub fn busy_pct(&self) -> u8 {
        if self.busy.is_empty() {
            return 0;
        }
        let sum: u32 = self.busy.iter().map(|&b| u32::from(b)).sum();
        (sum / self.busy.len() as u32) as u8
    }

    /// Y-axis bounds (dBm) used by [`Self::graph_path`]: 10 dB steps, ≥ 30 dB tall.
    pub fn graph_bounds(&self) -> (i16, i16) {
        let (Some(min), Some(max)) = (self.floors.iter().min(), self.floors.iter().max()) else {
            return (-130, -100);
        };
        let lo = (min - 3).div_euclid(10) * 10;
        let hi = ((max + 3 + 9).div_euclid(10) * 10).max(lo + 30);
        (lo, hi)
    }

    /// SVG polyline of the per-second floors on a [`GRAPH_W`]×[`GRAPH_H`]
    /// canvas. The newest second sits at the right edge, so the trace scrolls in.
    pub fn graph_path(&self) -> String {
        let mut path = String::new();
        let n = self.floors.len();
        if n == 0 {
            let _ = write!(path, "M 0 {GRAPH_H} L {GRAPH_W} {GRAPH_H}");
            return path;
        }
        let (lo, hi) = self.graph_bounds();
        let span = i32::from(hi - lo).max(1);
        let y_of = |f: i16| -> i32 {
            (GRAPH_H - (i32::from(f) - i32::from(lo)) * GRAPH_H / span).clamp(0, GRAPH_H)
        };
        let first_slot = WINDOW_SECS - n;
        for (i, &f) in self.floors.iter().enumerate() {
            let x = (first_slot + i) as i32 * GRAPH_W / (WINDOW_SECS as i32 - 1);
            let cmd = if i == 0 { 'M' } else { 'L' };
            if i > 0 {
                path.push(' ');
            }
            let _ = write!(path, "{cmd} {x} {}", y_of(f));
        }
        if n == 1 {
            let _ = write!(path, " L {GRAPH_W} {}", y_of(self.floors[0]));
        }
        path
    }
}

// ---------------------------------------------------------------------------
// Link budget helpers
// ---------------------------------------------------------------------------

/// `10·log10(bw_hz)` rounded, for the SX1262 bandwidth steps.
fn ten_log10_bw(bw_hz: u32) -> i16 {
    match bw_hz {
        0..=9_000 => 39,
        9_001..=13_000 => 40,
        13_001..=18_000 => 42,
        18_001..=25_000 => 43,
        25_001..=36_000 => 45,
        36_001..=50_000 => 46,
        50_001..=90_000 => 48,
        90_001..=180_000 => 51,
        180_001..=350_000 => 54,
        _ => 57,
    }
}

/// Thermal noise in the receive bandwidth plus the SX1262 boosted-LNA noise
/// figure (~6 dB): the quietest floor a clean site should read.
pub fn expected_floor_dbm(bw_hz: u32) -> i16 {
    -174 + ten_log10_bw(bw_hz) + 6
}

/// LoRa demodulator SNR limit in tenths of a dB (SX126x datasheet).
pub fn snr_limit_x10(sf: u8) -> i16 {
    match sf {
        0..=5 => -25,
        6 => -50,
        7 => -75,
        8 => -100,
        9 => -125,
        10 => -150,
        11 => -175,
        _ => -200,
    }
}

/// Datasheet-style sensitivity for a preset (expected floor + SNR limit).
pub fn sensitivity_dbm(sf: u8, bw_hz: u32) -> i16 {
    expected_floor_dbm(bw_hz) + snr_limit_x10(sf) / 10
}

/// Highest TX power RF Doctor will recommend: the community preset's value,
/// else a conservative per-band default (US 902–928 MHz → 22, others → 14).
pub fn max_tx_dbm(preset_name: &str, freq_hz: u32) -> i8 {
    if let Some(p) = community_presets().iter().find(|p| p.name == preset_name.trim()) {
        if let Ok(v) = p.tx_dbm_str.parse::<i8>() {
            return v.clamp(-9, 22);
        }
    }
    if (902_000_000..=928_000_000).contains(&freq_hz) {
        22
    } else {
        14
    }
}

// ---------------------------------------------------------------------------
// Self-noise A/B sequencer
// ---------------------------------------------------------------------------

/// A device subsystem the self-noise test can switch off briefly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Source {
    Backlight = 1,
    Wifi = 2,
    Bluetooth = 3,
    Gps = 4,
    KbLight = 5,
}

impl Source {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Backlight),
            2 => Some(Self::Wifi),
            3 => Some(Self::Bluetooth),
            4 => Some(Self::Gps),
            5 => Some(Self::KbLight),
            _ => None,
        }
    }

    /// Wait after switching off before measuring (rails, radio teardown, AGC).
    pub const fn off_settle_ms(self) -> u64 {
        match self {
            Self::Wifi | Self::Bluetooth => 600,
            Self::Gps => 300,
            Self::Backlight | Self::KbLight => 120,
        }
    }

    /// Wait after switching back on before the next measurement starts.
    pub const fn on_settle_ms(self) -> u64 {
        match self {
            Self::Wifi | Self::Bluetooth => 1_500,
            Self::Gps => 400,
            Self::Backlight | Self::KbLight => 120,
        }
    }
}

/// A hardware switch the sequencer asks the host to perform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggle {
    Off(Source),
    On(Source),
}

/// Floor with a source on vs off; `delta_db` is how much it raises the floor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoiseResult {
    pub source: Source,
    pub on_dbm: Option<i16>,
    pub off_dbm: Option<i16>,
    pub delta_db: Option<i16>,
}

/// Measurement window length per state.
pub const MEASURE_MS: u64 = 1_200;
/// Give up on a window after this long (radio stopped sampling).
pub const MEASURE_TIMEOUT_MS: u64 = 4_000;
/// Samples needed for a trustworthy median.
pub const MIN_MEASURE_SAMPLES: usize = 5;
/// Leading samples dropped at the start of each window (AGC / rail transients).
const DROP_SAMPLES: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    MeasureOn,
    SettleOff,
    MeasureOff,
    SettleOn,
    Done,
}

/// On → off → on A/B test over each enabled source, one at a time.
///
/// Drive it with [`Self::tick`]; whenever it returns a [`Toggle`] the host
/// must switch that source. [`Self::abort`] returns the switch needed to put
/// a source that is currently off back on, so nothing is left disabled.
#[derive(Clone, Debug)]
pub struct SelfNoiseTest {
    sources: Vec<Source>,
    idx: usize,
    phase: Phase,
    phase_at: u64,
    window: Vec<i16>,
    dropped: u8,
    on_median: Option<i16>,
    results: Vec<NoiseResult>,
    aborted: bool,
}

impl SelfNoiseTest {
    pub fn new(sources: &[Source], now_ms: u64) -> Self {
        Self {
            sources: sources.to_vec(),
            idx: 0,
            phase: if sources.is_empty() { Phase::Done } else { Phase::MeasureOn },
            phase_at: now_ms,
            window: Vec::new(),
            dropped: 0,
            on_median: None,
            results: Vec::new(),
            aborted: false,
        }
    }

    pub fn tick(&mut self, now_ms: u64, sample: Option<i16>) -> Option<Toggle> {
        let src = *self.sources.get(self.idx)?;
        let elapsed = now_ms.saturating_sub(self.phase_at);
        match self.phase {
            Phase::MeasureOn | Phase::MeasureOff => {
                if let Some(s) = sample.filter(|&s| is_valid_sample(s)) {
                    if self.dropped < DROP_SAMPLES {
                        self.dropped += 1;
                    } else if self.window.len() < MAX_SAMPLES_PER_SEC * 4 {
                        self.window.push(s);
                    }
                }
                let enough = elapsed >= MEASURE_MS && self.window.len() >= MIN_MEASURE_SAMPLES;
                if !enough && elapsed < MEASURE_TIMEOUT_MS {
                    return None;
                }
                let med = if self.window.len() >= MIN_MEASURE_SAMPLES { median(&self.window) } else { None };
                self.window.clear();
                self.dropped = 0;
                self.phase_at = now_ms;
                if self.phase == Phase::MeasureOn {
                    self.on_median = med;
                    self.phase = Phase::SettleOff;
                    Some(Toggle::Off(src))
                } else {
                    let on = self.on_median.take();
                    self.results.push(NoiseResult {
                        source: src,
                        on_dbm: on,
                        off_dbm: med,
                        delta_db: on.zip(med).map(|(a, b)| a - b),
                    });
                    self.phase = Phase::SettleOn;
                    Some(Toggle::On(src))
                }
            }
            Phase::SettleOff => {
                if elapsed >= src.off_settle_ms() {
                    self.phase = Phase::MeasureOff;
                    self.phase_at = now_ms;
                }
                None
            }
            Phase::SettleOn => {
                if elapsed >= src.on_settle_ms() {
                    self.idx += 1;
                    self.phase = if self.idx >= self.sources.len() { Phase::Done } else { Phase::MeasureOn };
                    self.phase_at = now_ms;
                }
                None
            }
            Phase::Done => None,
        }
    }

    /// The source currently switched off by the test, if any.
    pub fn source_off(&self) -> Option<Source> {
        match self.phase {
            Phase::SettleOff | Phase::MeasureOff => self.sources.get(self.idx).copied(),
            _ => None,
        }
    }

    /// Stops the test; returns the switch that restores a disabled source.
    pub fn abort(&mut self) -> Option<Toggle> {
        let restore = self.source_off().map(Toggle::On);
        if self.phase != Phase::Done {
            self.aborted = true;
            self.phase = Phase::Done;
        }
        restore
    }

    pub fn is_done(&self) -> bool {
        self.phase == Phase::Done
    }

    pub fn was_aborted(&self) -> bool {
        self.aborted
    }

    /// Source being measured right now (`None` once finished).
    pub fn current(&self) -> Option<Source> {
        if self.is_done() {
            None
        } else {
            self.sources.get(self.idx).copied()
        }
    }

    pub fn progress_pct(&self) -> u8 {
        if self.sources.is_empty() || self.is_done() {
            return 100;
        }
        let step = match self.phase {
            Phase::MeasureOn => 0,
            Phase::SettleOff => 1,
            Phase::MeasureOff => 2,
            Phase::SettleOn | Phase::Done => 3,
        };
        ((self.idx * 4 + step) * 100 / (self.sources.len() * 4)) as u8
    }

    pub fn results(&self) -> &[NoiseResult] {
        &self.results
    }
}

/// Floor with the USB charger plugged in vs unplugged (the charger cannot be
/// switched from software, so it is compared across separate runs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChargerCompare {
    pub plugged_dbm: Option<i16>,
    pub unplugged_dbm: Option<i16>,
}

impl ChargerCompare {
    pub fn record(&mut self, charging: bool, floor_dbm: i16) {
        if charging {
            self.plugged_dbm = Some(floor_dbm);
        } else {
            self.unplugged_dbm = Some(floor_dbm);
        }
    }

    /// How much the charger raises the floor, once both states were measured.
    pub fn delta_db(&self) -> Option<i16> {
        self.plugged_dbm.zip(self.unplugged_dbm).map(|(p, u)| p - u)
    }
}

// ---------------------------------------------------------------------------
// Two-way repeater reach
// ---------------------------------------------------------------------------

/// One repeater's Discover reply: how it heard us and how we heard it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReachSample {
    /// Repeater's SNR of our request, tenths of a dB (`None` when not reported).
    pub remote_snr_x10: Option<i32>,
    pub local_snr_x10: i32,
    pub local_rssi: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReachSummary {
    /// Repeaters that answered with a remote SNR.
    pub replies: u8,
    pub median_remote_x10: i32,
    pub median_local_x10: i32,
    /// Median of (we hear them − they hear us); positive = they hear us worse.
    pub median_gap_x10: i32,
    pub worst_gap_x10: i32,
}

fn median_i32(v: &mut [i32]) -> i32 {
    if v.is_empty() {
        return 0;
    }
    insertion_sort_by_key(v, |&x| x);
    v[(v.len() - 1) / 2]
}

/// Summarises the two-way replies; samples without a remote SNR are ignored.
pub fn summarize_reach(samples: &[ReachSample]) -> ReachSummary {
    let mut remote = Vec::new();
    let mut local = Vec::new();
    let mut gaps = Vec::new();
    for s in samples {
        if let Some(r) = s.remote_snr_x10 {
            remote.push(r);
            local.push(s.local_snr_x10);
            gaps.push(s.local_snr_x10 - r);
        }
    }
    let worst = gaps.iter().copied().max().unwrap_or(0);
    ReachSummary {
        replies: remote.len().min(255) as u8,
        median_remote_x10: median_i32(&mut remote),
        median_local_x10: median_i32(&mut local),
        median_gap_x10: median_i32(&mut gaps),
        worst_gap_x10: worst,
    }
}

// ---------------------------------------------------------------------------
// Rule engine
// ---------------------------------------------------------------------------

/// Finding codes (the app maps each to a title and explanation).
pub mod code {
    pub const RADIO_DEAD: u8 = 1;
    pub const NO_REPLY: u8 = 2;
    pub const ASYMMETRIC: u8 = 3;
    pub const WEAK_LINK: u8 = 4;
    pub const CONGESTED: u8 = 5;
    pub const INTERFERER: u8 = 6;
    pub const REGION: u8 = 7;
    pub const SELF_BACKLIGHT: u8 = 8;
    pub const SELF_WIFI: u8 = 9;
    pub const SELF_BT: u8 = 10;
    pub const SELF_GPS: u8 = 11;
    pub const SELF_KBLIGHT: u8 = 12;
    pub const SELF_CHARGER: u8 = 13;
}

/// One-tap fixes. Each is a settings change that keeps the node on its mesh
/// (never frequency, spreading factor, or bandwidth).
pub mod fix {
    pub const NONE: u8 = 0;
    pub const TX_MAX: u8 = 1;
    pub const WIFI_OFF: u8 = 2;
    pub const BT_OFF: u8 = 3;
    pub const GPS_OFF: u8 = 4;
    pub const KBLIGHT_OFF: u8 = 5;
    pub const REGION_PRESET: u8 = 6;
    pub const CR_4_8: u8 = 7;
}

pub const SEV_INFO: u8 = 0;
pub const SEV_WARN: u8 = 1;
pub const SEV_BAD: u8 = 2;

/// Findings shown at most (the Verdict tab and the widget budget).
pub const MAX_FINDINGS: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Finding {
    pub code: u8,
    pub severity: u8,
    /// Code-specific number (dB, %, …) shown next to the title.
    pub value: i16,
    pub fix: u8,
}

/// Everything the rules look at, gathered by the host.
#[derive(Clone, Debug, Default)]
pub struct Inputs<'a> {
    pub radio_ok: bool,
    pub floor_dbm: Option<i16>,
    pub busy_pct: u8,
    pub bw_hz: u32,
    pub sf: u8,
    pub cr: u8,
    pub tx_dbm: i8,
    pub max_tx_dbm: i8,
    pub lbt_defers: u32,
    pub tx_pkts: u32,
    pub noise: &'a [NoiseResult],
    pub charger_delta_db: Option<i16>,
    /// `Some` once a repeater probe finished.
    pub reach: Option<ReachSummary>,
    /// GPS region preset differs from the active preset.
    pub region_mismatch: bool,
    pub preset_locked: bool,
}

/// Self-noise above this raises a finding.
pub const SELF_NOISE_WARN_DB: i16 = 5;
/// Busy share treated as congestion.
pub const CONGESTED_PCT: u8 = 40;
/// Floor rise over thermal treated as local interference.
pub const INTERFERER_RISE_DB: i16 = 15;
/// They-hear-you deficit treated as an asymmetric link (tenths of a dB).
pub const ASYMMETRIC_GAP_X10: i32 = 60;
/// Remote SNR within this of the decode limit is a weak link (tenths of a dB).
pub const WEAK_MARGIN_X10: i32 = 50;

fn sev_for(value: i32, warn: i32, bad: i32) -> u8 {
    if value >= bad {
        SEV_BAD
    } else if value >= warn {
        SEV_WARN
    } else {
        SEV_INFO
    }
}

fn clamp_i16(v: i32) -> i16 {
    v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

/// Applies every rule and returns up to [`MAX_FINDINGS`], worst first.
pub fn evaluate(i: &Inputs<'_>) -> Vec<Finding> {
    let mut out: Vec<Finding> = Vec::new();
    if !i.radio_ok {
        out.push(Finding { code: code::RADIO_DEAD, severity: SEV_BAD, value: 0, fix: fix::NONE });
        return out;
    }
    let tx_fix = if i.tx_dbm < i.max_tx_dbm { fix::TX_MAX } else { fix::NONE };

    if let Some(r) = i.reach {
        if r.replies == 0 {
            out.push(Finding { code: code::NO_REPLY, severity: SEV_BAD, value: 0, fix: tx_fix });
        } else {
            if r.median_gap_x10 >= ASYMMETRIC_GAP_X10 {
                out.push(Finding {
                    code: code::ASYMMETRIC,
                    severity: sev_for(r.median_gap_x10, ASYMMETRIC_GAP_X10, ASYMMETRIC_GAP_X10 + 40),
                    value: clamp_i16(r.median_gap_x10 / 10),
                    fix: tx_fix,
                });
            }
            let margin_x10 = r.median_remote_x10 - i32::from(snr_limit_x10(i.sf));
            if margin_x10 < WEAK_MARGIN_X10 {
                let cr_ok = i.cr < 8 && i.busy_pct < CONGESTED_PCT && !i.preset_locked;
                let already_tx = out.iter().any(|f| f.fix == fix::TX_MAX);
                let fix = if cr_ok {
                    fix::CR_4_8
                } else if !already_tx {
                    tx_fix
                } else {
                    fix::NONE
                };
                out.push(Finding {
                    code: code::WEAK_LINK,
                    severity: SEV_WARN,
                    value: clamp_i16(margin_x10 / 10),
                    fix,
                });
            }
        }
    }

    if let Some(floor) = i.floor_dbm {
        let rise = floor - expected_floor_dbm(i.bw_hz);
        if rise >= INTERFERER_RISE_DB {
            out.push(Finding {
                code: code::INTERFERER,
                severity: sev_for(i32::from(rise), i32::from(INTERFERER_RISE_DB), 25),
                value: rise,
                fix: fix::NONE,
            });
        }
    }

    let defer_pct = if i.tx_pkts >= 5 { (i.lbt_defers * 100 / i.tx_pkts).min(100) } else { 0 };
    let congestion = u32::from(i.busy_pct).max(defer_pct);
    if congestion >= u32::from(CONGESTED_PCT) {
        out.push(Finding {
            code: code::CONGESTED,
            severity: sev_for(congestion as i32, i32::from(CONGESTED_PCT), 70),
            value: congestion as i16,
            fix: fix::NONE,
        });
    }

    for n in i.noise {
        let Some(delta) = n.delta_db.filter(|&d| d >= SELF_NOISE_WARN_DB) else { continue };
        let (code, fix) = match n.source {
            Source::Backlight => (code::SELF_BACKLIGHT, fix::NONE),
            Source::Wifi => (code::SELF_WIFI, fix::WIFI_OFF),
            Source::Bluetooth => (code::SELF_BT, fix::BT_OFF),
            Source::Gps => (code::SELF_GPS, fix::GPS_OFF),
            Source::KbLight => (code::SELF_KBLIGHT, fix::KBLIGHT_OFF),
        };
        out.push(Finding { code, severity: sev_for(i32::from(delta), 5, 10), value: delta, fix });
    }
    if let Some(delta) = i.charger_delta_db.filter(|&d| d >= SELF_NOISE_WARN_DB) {
        out.push(Finding {
            code: code::SELF_CHARGER,
            severity: sev_for(i32::from(delta), 5, 10),
            value: delta,
            fix: fix::NONE,
        });
    }

    if i.region_mismatch {
        out.push(Finding {
            code: code::REGION,
            severity: if i.preset_locked { SEV_INFO } else { SEV_WARN },
            value: 0,
            fix: if i.preset_locked { fix::NONE } else { fix::REGION_PRESET },
        });
    }

    // Stable (insertion) sort keeps rule order (link problems first) within a severity.
    insertion_sort_by(&mut out, |a, b| b.severity.cmp(&a.severity));
    out.truncate(MAX_FINDINGS);
    out
}

/// Overall health: the worst finding's severity (`SEV_INFO` when clear).
pub fn health(findings: &[Finding]) -> u8 {
    findings.iter().map(|f| f.severity).max().unwrap_or(SEV_INFO)
}

// ---------------------------------------------------------------------------
// Host snapshot (what the `.mapp` reads through `RFD_I32_AT`)
// ---------------------------------------------------------------------------

/// Scalar keys: `RFD_I32_AT` with field 0 and `idx` = key.
pub mod key {
    /// Seconds of floor history (0 = still measuring).
    pub const SECS: u16 = 0;
    pub const FLOOR: u16 = 1;
    pub const PEAK: u16 = 2;
    pub const BUSY: u16 = 3;
    /// Floor rise over the thermal floor for this bandwidth (dB).
    pub const RISE: u16 = 4;
    /// Effective sensitivity: measured floor + SNR limit (dBm).
    pub const SENS: u16 = 5;
    pub const LBT_DEFERS: u16 = 6;
    pub const LBT_WAIT_MS: u16 = 7;
    /// Self-noise test: 0 idle, 1 running, 2 done, 3 aborted.
    pub const TEST_STATE: u16 = 8;
    pub const TEST_PCT: u16 = 9;
    /// [`super::Source`] id being measured (0 = none).
    pub const TEST_SOURCE: u16 = 10;
    pub const GRAPH_LO: u16 = 11;
    pub const GRAPH_HI: u16 = 12;
    pub const NOISE_COUNT: u16 = 13;
    pub const FINDING_COUNT: u16 = 14;
    /// Worst severity (0 clear, 1 warn, 2 bad).
    pub const HEALTH: u16 = 15;
    pub const RADIO_OK: u16 = 16;
    pub const CHARGING: u16 = 17;
    /// Charger floor delta in dB, or [`super::NO_VALUE`].
    pub const CHARGER_DELTA: u16 = 18;
    /// Thermal floor expected for this bandwidth (dBm).
    pub const EXPECTED: u16 = 19;
    /// Repeater probe: 0 never run, 1 running, 2 done.
    pub const REACH_STATE: u16 = 20;
    pub const REACH_REPLIES: u16 = 21;
    pub const REACH_GAP: u16 = 22;
    pub const COUNT: usize = 23;
}

/// Row fields: `RFD_I32_AT` with `(field << 16) | row`.
pub mod field {
    pub const SCALAR: i32 = 0;
    pub const NOISE_SOURCE: i32 = 1;
    pub const NOISE_DELTA: i32 = 2;
    pub const FINDING_CODE: i32 = 3;
    pub const FINDING_SEVERITY: i32 = 4;
    pub const FINDING_VALUE: i32 = 5;
    pub const FINDING_FIX: i32 = 6;
}

/// Sentinel for "no measurement".
pub const NO_VALUE: i32 = -9999;

/// Self-noise test progress as reported to the app.
pub mod test_state {
    pub const IDLE: i32 = 0;
    pub const RUNNING: i32 = 1;
    pub const DONE: i32 = 2;
    pub const ABORTED: i32 = 3;
}

/// Numbers-only view of the RF Doctor engine for one `.mapp` tick.
#[derive(Clone, Debug, Default)]
pub struct RfdSnapshot {
    pub scalars: [i32; key::COUNT],
    pub noise: Vec<NoiseResult>,
    pub findings: Vec<Finding>,
    pub graph_path: String,
}

impl RfdSnapshot {
    /// Before any measurement: radio presumed fine, every reading empty.
    pub fn idle(sf: u8, bw_hz: u32) -> Self {
        let mut s = Self::default();
        s.fill_floor(&FloorWindow::new(), sf, bw_hz);
        s.set(key::RADIO_OK, 1);
        s.set(key::CHARGER_DELTA, NO_VALUE);
        s.set(key::REACH_GAP, NO_VALUE);
        s
    }

    pub fn set(&mut self, k: u16, v: i32) {
        if let Some(slot) = self.scalars.get_mut(usize::from(k)) {
            *slot = v;
        }
    }

    pub fn get(&self, k: u16) -> i32 {
        self.scalars.get(usize::from(k)).copied().unwrap_or(0)
    }

    /// Fills floor/graph/link-budget scalars from a window and preset.
    pub fn fill_floor(&mut self, w: &FloorWindow, sf: u8, bw_hz: u32) {
        let expected = expected_floor_dbm(bw_hz);
        self.set(key::SECS, w.seconds() as i32);
        self.set(key::EXPECTED, i32::from(expected));
        self.set(key::BUSY, i32::from(w.busy_pct()));
        match w.floor_dbm() {
            Some(f) => {
                self.set(key::FLOOR, i32::from(f));
                self.set(key::RISE, i32::from(f - expected));
                self.set(key::SENS, i32::from(f) + i32::from(snr_limit_x10(sf)) / 10);
            }
            None => {
                self.set(key::FLOOR, NO_VALUE);
                self.set(key::RISE, NO_VALUE);
                self.set(key::SENS, NO_VALUE);
            }
        }
        self.set(key::PEAK, w.peak_dbm().map_or(NO_VALUE, i32::from));
        let (lo, hi) = w.graph_bounds();
        self.set(key::GRAPH_LO, i32::from(lo));
        self.set(key::GRAPH_HI, i32::from(hi));
        self.graph_path = w.graph_path();
    }

    /// Stores findings plus their count and overall health.
    pub fn set_findings(&mut self, findings: Vec<Finding>) {
        self.set(key::FINDING_COUNT, findings.len() as i32);
        self.set(key::HEALTH, i32::from(health(&findings)));
        self.findings = findings;
    }

    pub fn set_noise(&mut self, noise: &[NoiseResult]) {
        self.set(key::NOISE_COUNT, noise.len() as i32);
        self.noise = noise.to_vec();
    }

    /// True when `fix_code` is offered by a current finding (guards `RFD_APPLY`).
    pub fn offers_fix(&self, fix_code: i32) -> bool {
        fix_code != i32::from(fix::NONE)
            && self.findings.iter().any(|f| i32::from(f.fix) == fix_code)
    }

    /// `RFD_I32_AT` lookup: packed `(field << 16) | idx`.
    pub fn i32_at(&self, packed: i32) -> i32 {
        let field = (packed >> 16) & 0xFFFF;
        let idx = (packed & 0xFFFF) as usize;
        match field {
            field::SCALAR => self.scalars.get(idx).copied().unwrap_or(0),
            field::NOISE_SOURCE => self.noise.get(idx).map_or(0, |n| i32::from(n.source as u8)),
            field::NOISE_DELTA => self
                .noise
                .get(idx)
                .and_then(|n| n.delta_db)
                .map_or(NO_VALUE, i32::from),
            field::FINDING_CODE => self.findings.get(idx).map_or(0, |f| i32::from(f.code)),
            field::FINDING_SEVERITY => self.findings.get(idx).map_or(0, |f| i32::from(f.severity)),
            field::FINDING_VALUE => self.findings.get(idx).map_or(0, |f| i32::from(f.value)),
            field::FINDING_FIX => self.findings.get(idx).map_or(0, |f| i32::from(f.fix)),
            _ => 0,
        }
    }
}

// ---------------------------------------------------------------------------
// Demo state (simulator, web demo, screenshots — never used on hardware)
// ---------------------------------------------------------------------------

/// Two demo repeaters for hosts without a radio: `(name, local SNR ×10,
/// remote SNR ×10, RSSI)`. The first one hears us much worse than we hear it.
pub const DEMO_REPEATERS: [(&str, i32, i32, i32); 2] =
    [("Hilltop RPT", 45, -40, -98), ("Downtown RPT", 95, 15, -84)];

/// Deterministic RF Doctor snapshot at `t_secs`: a slowly moving floor with
/// occasional packets, a finished self-noise test (Wi-Fi +7 dB), and a
/// finished reach check over [`DEMO_REPEATERS`].
pub fn demo_snapshot(t_secs: u32) -> RfdSnapshot {
    const SF: u8 = 7;
    const BW: u32 = 62_500;
    let mut w = FloorWindow::new();
    let mut rng = 0x2545_F491u32;
    for s in 0..WINDOW_SECS as u32 {
        let phase = ((t_secs + s) % 24) as i16;
        let base = -114 + if phase < 12 { phase / 3 } else { (24 - phase) / 3 };
        for _ in 0..20 {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            let jitter = (rng % 5) as i16 - 2;
            w.push(if rng % 29 == 0 { -88 + jitter } else { base + jitter });
        }
        w.roll_second();
    }
    let noise = [
        NoiseResult { source: Source::Backlight, on_dbm: Some(-112), off_dbm: Some(-112), delta_db: Some(0) },
        NoiseResult { source: Source::Wifi, on_dbm: Some(-105), off_dbm: Some(-112), delta_db: Some(7) },
        NoiseResult { source: Source::Bluetooth, on_dbm: Some(-111), off_dbm: Some(-112), delta_db: Some(1) },
        NoiseResult { source: Source::Gps, on_dbm: Some(-110), off_dbm: Some(-112), delta_db: Some(2) },
    ];
    let samples: Vec<ReachSample> = DEMO_REPEATERS
        .iter()
        .map(|&(_, local, remote, rssi)| ReachSample {
            remote_snr_x10: Some(remote),
            local_snr_x10: local,
            local_rssi: rssi,
        })
        .collect();
    let reach = summarize_reach(&samples);

    let mut snap = RfdSnapshot::idle(SF, BW);
    snap.fill_floor(&w, SF, BW);
    snap.set(key::LBT_DEFERS, 3);
    snap.set(key::LBT_WAIT_MS, 210);
    snap.set(key::TEST_STATE, test_state::DONE);
    snap.set(key::TEST_PCT, 100);
    snap.set(key::REACH_STATE, 2);
    snap.set(key::REACH_REPLIES, i32::from(reach.replies));
    snap.set(key::REACH_GAP, reach.median_gap_x10);
    snap.set_noise(&noise);
    let findings = evaluate(&Inputs {
        radio_ok: true,
        floor_dbm: w.floor_dbm(),
        busy_pct: w.busy_pct(),
        bw_hz: BW,
        sf: SF,
        cr: 5,
        tx_dbm: 20,
        max_tx_dbm: 22,
        lbt_defers: 3,
        tx_pkts: 12,
        noise: &noise,
        charger_delta_db: None,
        reach: Some(reach),
        region_mismatch: false,
        preset_locked: false,
    });
    snap.set_findings(findings);
    snap
}

/// Self-noise test length in the demo host.
const DEMO_TEST_SECS: u32 = 15;
/// Reach scan length in the demo host.
const DEMO_SCAN_SECS: u32 = 4;

/// Radio-less RF Doctor host for the simulator, the web demo, and UI tests:
/// [`demo_snapshot`] plus a simulated self-noise test, reach scan, and fixes
/// (an applied fix removes the findings that offered it).
pub struct DemoHost {
    t_secs: u32,
    test_started: Option<u32>,
    test_aborted: bool,
    scan_until: Option<u32>,
    applied: Vec<u8>,
    snap: RfdSnapshot,
    /// Last fix applied (for a host toast); taken by the caller.
    pub last_applied: Option<u8>,
}

impl Default for DemoHost {
    fn default() -> Self {
        Self::new()
    }
}

impl DemoHost {
    pub fn new() -> Self {
        Self {
            t_secs: 0,
            test_started: None,
            test_aborted: false,
            scan_until: None,
            applied: Vec::new(),
            snap: demo_snapshot(0),
            last_applied: None,
        }
    }

    /// Moves demo time to `t_secs` and rebuilds the snapshot.
    pub fn advance(&mut self, t_secs: u32) {
        self.t_secs = t_secs;
        let mut snap = demo_snapshot(t_secs);
        if let Some(start) = self.test_started {
            let el = t_secs.saturating_sub(start);
            if el >= DEMO_TEST_SECS {
                self.test_started = None;
            } else {
                let all = snap.noise.clone();
                let done = (el as usize * all.len() / DEMO_TEST_SECS as usize).min(all.len());
                snap.set(key::TEST_STATE, test_state::RUNNING);
                snap.set(key::TEST_PCT, (el * 100 / DEMO_TEST_SECS) as i32);
                snap.set(key::TEST_SOURCE, all.get(done).map_or(0, |n| n.source as i32));
                snap.set_noise(&all[..done]);
            }
        } else if self.test_aborted {
            snap.set(key::TEST_STATE, test_state::ABORTED);
        }
        if self.scan_until.is_some_and(|u| t_secs < u) {
            snap.set(key::REACH_STATE, 1);
        } else {
            self.scan_until = None;
        }
        let findings: Vec<Finding> =
            snap.findings.iter().copied().filter(|f| !self.applied.contains(&f.fix)).collect();
        snap.set_findings(findings);
        self.snap = snap;
    }

    pub fn snapshot(&self) -> &RfdSnapshot {
        &self.snap
    }
}

impl crate::mapp_vm::HostContext for DemoHost {
    fn node_name(&self) -> &str { "Metis-Demo" }
    fn public_key_short(&self) -> &str { "8F9188D1" }
    fn battery_pct(&self) -> i32 { 87 }
    fn battery_mv(&self) -> i32 { 4080 }
    fn uptime_secs(&self) -> i32 { self.t_secs as i32 }
    fn lora_freq_mhz(&self) -> &str { "927.875 MHz" }
    fn lora_rssi(&self) -> i32 { -96 }
    fn lora_snr_x10(&self) -> i32 { 45 }
    fn contacts_count(&self) -> i32 { 6 }
    fn messages_count(&self) -> i32 { 12 }
    fn gps_has_fix(&self) -> bool { false }
    fn gps_sats(&self) -> i32 { 0 }
    fn gps_lat_e6(&self) -> i32 { 0 }
    fn gps_lon_e6(&self) -> i32 { 0 }
    fn rfd_i32_at(&self, packed: i32) -> i32 { self.snap.i32_at(packed) }
    fn rfd_graph_path(&self) -> &str { &self.snap.graph_path }
    fn on_rfd_selftest(&mut self) {
        self.test_started = Some(self.t_secs);
        self.test_aborted = false;
        self.advance(self.t_secs);
    }
    fn on_rfd_abort(&mut self) {
        if self.test_started.take().is_some() {
            self.test_aborted = true;
        }
        self.advance(self.t_secs);
    }
    fn on_rfd_apply(&mut self, fix_code: i32) {
        if !self.snap.offers_fix(fix_code) {
            return;
        }
        if let Ok(f) = u8::try_from(fix_code) {
            self.applied.push(f);
            self.last_applied = Some(f);
        }
        self.advance(self.t_secs);
    }
    fn disc_count(&self) -> i32 { DEMO_REPEATERS.len() as i32 }
    fn disc_scanning(&self) -> bool { self.scan_until.is_some() }
    fn disc_secs_left(&self) -> i32 {
        self.scan_until.map_or(0, |u| u.saturating_sub(self.t_secs) as i32)
    }
    fn disc_i32_at(&self, packed: i32) -> i32 {
        let Some(&(_, local, remote, rssi)) = DEMO_REPEATERS.get((packed & 0xFFFF) as usize) else {
            return 0;
        };
        match packed >> 16 {
            0 => rssi,
            1 => local,
            2 => 1,
            5 => remote,
            _ => 0,
        }
    }
    fn disc_str_at(&self, packed: i32) -> &str {
        match (packed >> 16, DEMO_REPEATERS.get((packed & 0xFFFF) as usize)) {
            (0, Some(r)) => r.0,
            (3, Some(_)) => "Repeater",
            _ => "",
        }
    }
    fn on_disc_scan_now(&mut self) {
        self.scan_until = Some(self.t_secs + DEMO_SCAN_SECS);
        self.advance(self.t_secs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_snapshot_has_fixable_findings_and_a_graph() {
        let s = demo_snapshot(0);
        assert_eq!(s.get(key::SECS), WINDOW_SECS as i32);
        assert!((-116..=-108).contains(&s.get(key::FLOOR)), "floor {}", s.get(key::FLOOR));
        assert!(s.graph_path.starts_with("M "));
        let codes: Vec<u8> = s.findings.iter().map(|f| f.code).collect();
        assert_eq!(codes, [code::ASYMMETRIC, code::WEAK_LINK, code::SELF_WIFI]);
        assert!(s.offers_fix(i32::from(fix::TX_MAX)));
        assert!(s.offers_fix(i32::from(fix::CR_4_8)));
        assert!(s.offers_fix(i32::from(fix::WIFI_OFF)));
        assert_ne!(demo_snapshot(7).graph_path, s.graph_path);
    }

    #[test]
    fn demo_host_simulates_test_scan_and_fixes() {
        use crate::mapp_vm::HostContext;
        let mut h = DemoHost::new();
        h.advance(10);
        h.on_rfd_selftest();
        h.advance(17);
        assert_eq!(h.snapshot().get(key::TEST_STATE), test_state::RUNNING);
        assert!(h.snapshot().get(key::TEST_PCT) > 0);
        h.advance(30);
        assert_eq!(h.snapshot().get(key::TEST_STATE), test_state::DONE);
        h.on_rfd_selftest();
        h.on_rfd_abort();
        assert_eq!(h.snapshot().get(key::TEST_STATE), test_state::ABORTED);

        h.on_disc_scan_now();
        assert!(h.disc_scanning());
        h.advance(40);
        assert!(!h.disc_scanning());

        h.on_rfd_apply(i32::from(fix::WIFI_OFF));
        assert_eq!(h.last_applied, Some(fix::WIFI_OFF));
        assert!(!h.snapshot().offers_fix(i32::from(fix::WIFI_OFF)));
        h.on_rfd_apply(i32::from(fix::REGION_PRESET));
        assert_eq!(h.last_applied, Some(fix::WIFI_OFF), "fixes no finding offers are ignored");
    }

    #[test]
    fn sample_filter_rejects_glitches() {
        assert!(is_valid_sample(-120));
        assert!(is_valid_sample(-5));
        assert!(!is_valid_sample(-4));
        assert!(!is_valid_sample(0));
        assert!(!is_valid_sample(-181));
    }

    #[test]
    fn percentile_and_median() {
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[-100]), Some(-100));
        assert_eq!(median(&[-90, -120, -110]), Some(-110));
        assert_eq!(percentile(&[-130, -120, -110, -100], 10), Some(-130));
        assert_eq!(percentile(&[-130, -120, -110, -100], 100), Some(-100));
    }

    #[test]
    fn lbt_estimator_seeds_falls_fast_rises_slow() {
        let mut e = NoiseFloorEstimator::new();
        for _ in 0..3 {
            e.update(-115);
        }
        assert_eq!(e.floor_dbm(), None, "needs seed samples");
        e.update(-115);
        assert_eq!(e.floor_dbm(), Some(-115));
        // A loud packet barely moves the floor.
        e.update(-70);
        assert!(e.floor_dbm().unwrap() <= -114);
        // A quieter reading pulls it down quickly.
        for _ in 0..8 {
            e.update(-125);
        }
        assert!(e.floor_dbm().unwrap() <= -123);
        assert!(e.is_busy(-100, LBT_MARGIN_DB));
        assert!(!e.is_busy(-120, LBT_MARGIN_DB));
        // Glitches are ignored and never read as busy.
        e.update(0);
        assert!(!e.is_busy(0, LBT_MARGIN_DB));
    }

    #[test]
    fn lbt_estimator_is_idle_until_seeded() {
        let e = NoiseFloorEstimator::new();
        assert!(!e.is_busy(-40, LBT_MARGIN_DB));
    }

    #[test]
    fn floor_window_stats_and_busy() {
        let mut w = FloorWindow::new();
        assert_eq!(w.floor_dbm(), None);
        assert_eq!(w.busy_pct(), 0);
        // 8 quiet samples + 2 packet samples => busy 20 %.
        for _ in 0..8 {
            w.push(-120);
        }
        w.push(-80);
        w.push(-85);
        assert!(!w.push(0));
        w.roll_second();
        assert_eq!(w.seconds(), 1);
        assert_eq!(w.floor_dbm(), Some(-120));
        assert_eq!(w.peak_dbm(), Some(-80));
        assert_eq!(w.busy_pct(), 20);
        // Empty seconds do not add buckets.
        w.roll_second();
        assert_eq!(w.seconds(), 1);
    }

    #[test]
    fn floor_window_caps_history() {
        let mut w = FloorWindow::new();
        for s in 0..(WINDOW_SECS + 5) {
            w.push(-120 + (s % 3) as i16);
            w.roll_second();
        }
        assert_eq!(w.seconds(), WINDOW_SECS);
        w.reset();
        assert_eq!(w.seconds(), 0);
    }

    #[test]
    fn graph_path_edges() {
        let mut w = FloorWindow::new();
        assert_eq!(w.graph_path(), "M 0 44 L 264 44");
        assert_eq!(w.graph_bounds(), (-130, -100));

        w.push(-118);
        w.roll_second();
        let p = w.graph_path();
        assert!(p.starts_with("M 264 "), "single point anchors at the right: {p}");
        assert!(p.contains(" L 264 "), "single point still draws a segment: {p}");

        for _ in 0..WINDOW_SECS {
            w.push(-110);
            w.roll_second();
        }
        let p = w.graph_path();
        assert!(p.starts_with("M 0 "));
        let (lo, hi) = w.graph_bounds();
        assert!(lo <= -113 && hi >= lo + 30);
        // Every coordinate stays on the canvas.
        for tok in p.split(' ').filter(|t| t.parse::<i32>().is_ok()) {
            let v: i32 = tok.parse().unwrap();
            assert!((0..=GRAPH_W).contains(&v));
        }
    }

    #[test]
    fn link_budget_matches_datasheet() {
        assert_eq!(expected_floor_dbm(125_000), -117);
        assert_eq!(expected_floor_dbm(62_500), -120);
        assert_eq!(expected_floor_dbm(250_000), -114);
        // SX1262 datasheet: SF7/125k ≈ -124 dBm, SF12/125k ≈ -137 dBm.
        assert_eq!(sensitivity_dbm(7, 125_000), -124);
        assert_eq!(sensitivity_dbm(12, 125_000), -137);
    }

    #[test]
    fn max_tx_follows_preset_then_band() {
        assert_eq!(max_tx_dbm("EU/UK (Narrow)", 869_618_000), 14);
        assert_eq!(max_tx_dbm("USA/Canada (Rec)", 910_525_000), 22);
        assert_eq!(max_tx_dbm("Custom", 915_000_000), 22);
        assert_eq!(max_tx_dbm("Custom", 868_000_000), 14);
        assert_eq!(max_tx_dbm("Custom", 433_000_000), 14);
    }

    fn run_until_done(t: &mut SelfNoiseTest, mut floor_for: impl FnMut(&[Source]) -> i16) -> Vec<Toggle> {
        let mut now = 0u64;
        let mut off: Vec<Source> = Vec::new();
        let mut toggles = Vec::new();
        while !t.is_done() && now < 120_000 {
            now += 50;
            let sample = Some(floor_for(&off));
            if let Some(tg) = t.tick(now, sample) {
                match tg {
                    Toggle::Off(s) => off.push(s),
                    Toggle::On(s) => off.retain(|&o| o != s),
                }
                toggles.push(tg);
            }
        }
        assert!(off.is_empty(), "every source switched back on");
        toggles
    }

    #[test]
    fn self_noise_sequence_measures_each_source() {
        let mut t = SelfNoiseTest::new(&[Source::Wifi, Source::Backlight], 0);
        assert_eq!(t.current(), Some(Source::Wifi));
        assert_eq!(t.progress_pct(), 0);
        // Wi-Fi adds 7 dB; the backlight adds nothing.
        let toggles = run_until_done(&mut t, |off| if off.contains(&Source::Wifi) { -120 } else { -113 });
        assert_eq!(
            toggles,
            [
                Toggle::Off(Source::Wifi),
                Toggle::On(Source::Wifi),
                Toggle::Off(Source::Backlight),
                Toggle::On(Source::Backlight),
            ]
        );
        assert!(t.is_done() && !t.was_aborted());
        assert_eq!(t.progress_pct(), 100);
        let r = t.results();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].delta_db, Some(7));
        assert_eq!(r[0].on_dbm, Some(-113));
        assert_eq!(r[0].off_dbm, Some(-120));
        assert_eq!(r[1].delta_db, Some(0));
    }

    #[test]
    fn self_noise_drops_transients_with_median() {
        let mut t = SelfNoiseTest::new(&[Source::Gps], 0);
        let mut n = 0u32;
        // Every 6th sample is a spike; the median ignores it.
        run_until_done(&mut t, |_| {
            n += 1;
            if n % 6 == 0 { -60 } else { -118 }
        });
        assert_eq!(t.results()[0].delta_db, Some(0));
    }

    #[test]
    fn self_noise_abort_restores_disabled_source() {
        let mut t = SelfNoiseTest::new(&[Source::Bluetooth], 0);
        let mut now = 0;
        let mut first = None;
        while first.is_none() {
            now += 50;
            first = t.tick(now, Some(-118));
        }
        assert_eq!(first, Some(Toggle::Off(Source::Bluetooth)));
        assert_eq!(t.source_off(), Some(Source::Bluetooth));
        assert_eq!(t.abort(), Some(Toggle::On(Source::Bluetooth)));
        assert!(t.is_done() && t.was_aborted());
        assert_eq!(t.source_off(), None);
        assert_eq!(t.abort(), None, "second abort is a no-op");
        assert_eq!(t.tick(now + 50, Some(-118)), None);
    }

    #[test]
    fn self_noise_without_samples_times_out() {
        let mut t = SelfNoiseTest::new(&[Source::KbLight], 0);
        let toggles = run_until_done(&mut t, |_| 0); // glitch-only readings
        assert_eq!(toggles.len(), 2);
        assert_eq!(t.results()[0].delta_db, None);
    }

    #[test]
    fn self_noise_empty_is_done() {
        let mut t = SelfNoiseTest::new(&[], 0);
        assert!(t.is_done());
        assert_eq!(t.tick(10, Some(-120)), None);
        assert_eq!(t.progress_pct(), 100);
    }

    #[test]
    fn charger_compare_needs_both_states() {
        let mut c = ChargerCompare::default();
        c.record(true, -112);
        assert_eq!(c.delta_db(), None);
        c.record(false, -119);
        assert_eq!(c.delta_db(), Some(7));
    }

    #[test]
    fn reach_summary_ignores_missing_remote() {
        let s = summarize_reach(&[
            ReachSample { remote_snr_x10: Some(-20), local_snr_x10: 60, local_rssi: -90 },
            ReachSample { remote_snr_x10: Some(10), local_snr_x10: 70, local_rssi: -88 },
            ReachSample { remote_snr_x10: None, local_snr_x10: 90, local_rssi: -80 },
        ]);
        assert_eq!(s.replies, 2);
        assert_eq!(s.median_remote_x10, -20);
        assert_eq!(s.median_gap_x10, 60);
        assert_eq!(s.worst_gap_x10, 80);
        assert_eq!(summarize_reach(&[]), ReachSummary::default());
    }

    fn base_inputs() -> Inputs<'static> {
        Inputs {
            radio_ok: true,
            floor_dbm: Some(-118),
            busy_pct: 5,
            bw_hz: 62_500,
            sf: 7,
            cr: 5,
            tx_dbm: 22,
            max_tx_dbm: 22,
            ..Inputs::default()
        }
    }

    fn codes(f: &[Finding]) -> Vec<u8> {
        f.iter().map(|f| f.code).collect()
    }

    #[test]
    fn clean_site_has_no_findings() {
        let f = evaluate(&base_inputs());
        assert!(f.is_empty());
        assert_eq!(health(&f), SEV_INFO);
    }

    #[test]
    fn dead_radio_masks_everything() {
        let i = Inputs { radio_ok: false, busy_pct: 90, ..base_inputs() };
        let f = evaluate(&i);
        assert_eq!(codes(&f), [code::RADIO_DEAD]);
        assert_eq!(health(&f), SEV_BAD);
    }

    #[test]
    fn asymmetric_link_offers_tx_max_only_below_cap() {
        let reach = Some(ReachSummary {
            replies: 2,
            median_remote_x10: 40,
            median_local_x10: 120,
            median_gap_x10: 80,
            worst_gap_x10: 90,
        });
        let low = Inputs { tx_dbm: 14, reach, ..base_inputs() };
        let f = evaluate(&low);
        assert_eq!(codes(&f), [code::ASYMMETRIC]);
        assert_eq!(f[0].fix, fix::TX_MAX);
        assert_eq!(f[0].value, 8);

        let maxed = Inputs { reach, ..base_inputs() };
        assert_eq!(evaluate(&maxed)[0].fix, fix::NONE);
    }

    #[test]
    fn no_reply_is_bad() {
        let i = Inputs { tx_dbm: 10, reach: Some(ReachSummary::default()), ..base_inputs() };
        let f = evaluate(&i);
        assert_eq!(codes(&f), [code::NO_REPLY]);
        assert_eq!(f[0].severity, SEV_BAD);
        assert_eq!(f[0].fix, fix::TX_MAX);
    }

    #[test]
    fn weak_link_prefers_cr_unless_locked_or_busy() {
        // SF7 limit -7.5 dB; remote -5 dB is only 2.5 dB of margin.
        let reach = Some(ReachSummary { replies: 1, median_remote_x10: -50, ..ReachSummary::default() });
        let f = evaluate(&Inputs { reach, ..base_inputs() });
        assert_eq!(codes(&f), [code::WEAK_LINK]);
        assert_eq!(f[0].fix, fix::CR_4_8);
        assert_eq!(f[0].value, 2);

        let locked = evaluate(&Inputs { reach, preset_locked: true, ..base_inputs() });
        assert_eq!(locked[0].fix, fix::NONE, "never offered when the preset is locked");

        let at_48 = evaluate(&Inputs { reach, cr: 8, tx_dbm: 17, ..base_inputs() });
        assert_eq!(at_48[0].fix, fix::TX_MAX);

        let busy = evaluate(&Inputs { reach, busy_pct: 50, ..base_inputs() });
        assert!(busy.iter().any(|f| f.code == code::WEAK_LINK && f.fix != fix::CR_4_8));
    }

    #[test]
    fn interferer_and_congestion() {
        let f = evaluate(&Inputs { floor_dbm: Some(-94), busy_pct: 75, ..base_inputs() });
        assert_eq!(codes(&f), [code::INTERFERER, code::CONGESTED]);
        assert!(f.iter().all(|f| f.severity == SEV_BAD && f.fix == fix::NONE));
        assert_eq!(f[0].value, 26);

        // A milder rise is a warning and sorts after a bad congestion finding.
        let f = evaluate(&Inputs { floor_dbm: Some(-102), busy_pct: 75, ..base_inputs() });
        assert_eq!(codes(&f), [code::CONGESTED, code::INTERFERER]);
        assert_eq!(f[1].severity, SEV_WARN);

        // LBT deferrals alone can flag congestion.
        let f = evaluate(&Inputs { lbt_defers: 3, tx_pkts: 6, ..base_inputs() });
        assert_eq!(codes(&f), [code::CONGESTED]);
        assert_eq!(f[0].value, 50);
        // ...but not from a handful of packets.
        assert!(evaluate(&Inputs { lbt_defers: 3, tx_pkts: 3, ..base_inputs() }).is_empty());
    }

    #[test]
    fn self_noise_findings_map_to_fixes() {
        let noise = [
            NoiseResult { source: Source::Wifi, on_dbm: Some(-110), off_dbm: Some(-121), delta_db: Some(11) },
            NoiseResult { source: Source::Backlight, on_dbm: Some(-114), off_dbm: Some(-120), delta_db: Some(6) },
            NoiseResult { source: Source::Gps, on_dbm: Some(-119), off_dbm: Some(-120), delta_db: Some(1) },
            NoiseResult { source: Source::Bluetooth, on_dbm: None, off_dbm: None, delta_db: None },
        ];
        let f = evaluate(&Inputs { noise: &noise, charger_delta_db: Some(8), ..base_inputs() });
        assert_eq!(codes(&f), [code::SELF_WIFI, code::SELF_BACKLIGHT, code::SELF_CHARGER]);
        assert_eq!(f[0].severity, SEV_BAD);
        assert_eq!(f[0].fix, fix::WIFI_OFF);
        assert_eq!(f[1].fix, fix::NONE);
    }

    #[test]
    fn region_mismatch_respects_lock() {
        let f = evaluate(&Inputs { region_mismatch: true, ..base_inputs() });
        assert_eq!(f[0].fix, fix::REGION_PRESET);
        let f = evaluate(&Inputs { region_mismatch: true, preset_locked: true, ..base_inputs() });
        assert_eq!((f[0].fix, f[0].severity), (fix::NONE, SEV_INFO));
    }

    #[test]
    fn findings_are_capped_and_sorted() {
        let noise: Vec<NoiseResult> = [Source::Wifi, Source::Bluetooth, Source::Gps, Source::KbLight, Source::Backlight]
            .iter()
            .map(|&s| NoiseResult { source: s, on_dbm: None, off_dbm: None, delta_db: Some(6) })
            .collect();
        let i = Inputs {
            noise: &noise,
            floor_dbm: Some(-90),
            region_mismatch: true,
            preset_locked: true,
            ..base_inputs()
        };
        let f = evaluate(&i);
        assert_eq!(f.len(), MAX_FINDINGS);
        assert_eq!(f[0].code, code::INTERFERER);
        assert!(f.windows(2).all(|w| w[0].severity >= w[1].severity));
    }

    #[test]
    fn snapshot_packing_and_fix_guard() {
        let mut s = RfdSnapshot::default();
        let mut w = FloorWindow::new();
        s.fill_floor(&w, 7, 62_500);
        assert_eq!(s.i32_at(i32::from(key::FLOOR)), NO_VALUE);
        assert_eq!(s.get(key::SECS), 0);
        for _ in 0..5 {
            w.push(-118);
        }
        w.roll_second();
        s.fill_floor(&w, 7, 62_500);
        assert_eq!(s.get(key::FLOOR), -118);
        assert_eq!(s.get(key::RISE), 2);
        assert_eq!(s.get(key::SENS), -125);
        assert_eq!(s.get(key::EXPECTED), -120);

        s.set_noise(&[NoiseResult { source: Source::Wifi, on_dbm: None, off_dbm: None, delta_db: Some(7) }]);
        assert_eq!(s.i32_at((field::NOISE_SOURCE << 16) | 0), Source::Wifi as i32);
        assert_eq!(s.i32_at((field::NOISE_DELTA << 16) | 0), 7);
        assert_eq!(s.i32_at((field::NOISE_DELTA << 16) | 3), NO_VALUE);

        s.set_findings(alloc::vec![Finding { code: code::SELF_WIFI, severity: SEV_WARN, value: 7, fix: fix::WIFI_OFF }]);
        assert_eq!(s.get(key::FINDING_COUNT), 1);
        assert_eq!(s.get(key::HEALTH), i32::from(SEV_WARN));
        assert_eq!(s.i32_at((field::FINDING_CODE << 16) | 0), i32::from(code::SELF_WIFI));
        assert_eq!(s.i32_at((field::FINDING_VALUE << 16) | 0), 7);
        assert_eq!(s.i32_at((field::FINDING_FIX << 16) | 0), i32::from(fix::WIFI_OFF));
        assert!(s.offers_fix(i32::from(fix::WIFI_OFF)));
        assert!(!s.offers_fix(i32::from(fix::TX_MAX)));
        assert!(!s.offers_fix(0));
        assert_eq!(s.i32_at(99 << 16), 0);
        assert_eq!(s.i32_at(500), 0);
    }
}
