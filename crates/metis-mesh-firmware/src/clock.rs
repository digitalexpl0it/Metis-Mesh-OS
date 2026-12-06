//! Wall-clock consensus, RTC persistence, and lock-screen packet graph.

use alloc::format;

use embassy_time::Instant;
use esp_hal::rtc_cntl::Rtc;
use metis_mesh_ui::{MetisMeshWindow, PktGraphPoint};
use slint::{ModelRc, SharedString, VecModel};

/// Earliest plausible wall-clock timestamp (Nov 2023); anything older is unsynced.
pub(crate) const MIN_VALID_UNIX: u32 = 1_700_000_000;

/// Synced wall-clock anchor: Unix seconds, monotonic anchor, source rank (0–2).
#[derive(Clone, Copy, Default)]
pub(crate) struct WallClock(pub(crate) Option<(u32, Instant, u8)>);

impl WallClock {
    #[inline]
    pub fn now_unix(&self) -> u32 {
        now_unix(self.0)
    }

    #[inline]
    pub fn set(&mut self, unix: u32, source: u8) {
        self.0 = Some((unix, Instant::now(), source));
    }

    #[inline]
    pub fn source(&self) -> Option<u8> {
        self.0.map(|(_, _, s)| s)
    }
}

impl core::ops::Deref for WallClock {
    type Target = Option<(u32, Instant, u8)>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl core::ops::DerefMut for WallClock {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Projects the synced wall clock forward from its last anchor, or zero when unsynced.
pub(crate) fn now_unix(wall_clock: Option<(u32, Instant, u8)>) -> u32 {
    wall_clock
        .map(|(base, at, _)| base.saturating_add(at.elapsed().as_secs() as u32))
        .unwrap_or(0)
}

/// Records a peer's advertised/message timestamp and returns a consensus Unix time once
/// at least 2 distinct peers agree within +/-5 minutes.
pub(crate) fn record_peer_clock_vote(
    votes: &mut alloc::vec::Vec<([u8; 32], u32, Instant)>,
    peer_key: [u8; 32],
    ts: u32,
) -> Option<u32> {
    let now = Instant::now();
    if let Some(existing) = votes.iter_mut().find(|(k, _, _)| *k == peer_key) {
        existing.1 = ts;
        existing.2 = now;
    } else {
        if votes.len() >= 8 {
            votes.remove(0);
        }
        votes.push((peer_key, ts, now));
    }
    let mut agree_count = 0usize;
    for &(k, v_ts, v_at) in votes.iter() {
        if k == peer_key {
            continue;
        }
        let proj = v_ts.saturating_add(v_at.elapsed().as_secs() as u32);
        if proj.abs_diff(ts) <= 300 {
            agree_count += 1;
        }
    }
    if agree_count >= 1 {
        Some(ts)
    } else {
        None
    }
}

const RTC_CLOCK_MAGIC: u32 = 0x4D54_434B; // "MTCK"

/// Survives soft reboot (Battery Saver CPU switch). Hard power-off clears RTC
/// RAM — pair with `storage::save_wall_clock_unix` for cold-boot restore.
/// Plain `.rtc_fast.bss` is zeroed on restart. (Tuples are not `Persistable`.)
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut RTC_CLOCK_MAGIC_W: u32 = 0;
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut RTC_CLOCK_UNIX: u32 = 0;
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut RTC_CLOCK_BASE_US: u64 = 0;

pub(crate) fn rtc_save_wall_clock(rtc: &Rtc<'_>, unix_secs: u32) {
    let now_us = rtc.time_since_power_up().as_micros();
    unsafe {
        RTC_CLOCK_MAGIC_W = RTC_CLOCK_MAGIC;
        RTC_CLOCK_UNIX = unix_secs;
        RTC_CLOCK_BASE_US = now_us;
    }
}

pub(crate) fn rtc_load_wall_clock(rtc: &Rtc<'_>) -> Option<u32> {
    let (magic, base_unix, base_us) =
        unsafe { (RTC_CLOCK_MAGIC_W, RTC_CLOCK_UNIX, RTC_CLOCK_BASE_US) };
    if magic != RTC_CLOCK_MAGIC || base_unix < MIN_VALID_UNIX {
        return None;
    }
    let now_us = rtc.time_since_power_up().as_micros();
    // Soft reboot resets `time_since_power_up`; keep the last absolute Unix time.
    if now_us < base_us {
        return Some(base_unix);
    }
    let elapsed_s = (now_us - base_us) / 1_000_000;
    base_unix.checked_add(elapsed_s as u32)
}

/// Formats a 30-minute slot index (`0..=47`) for lock-screen graph labels.
pub(crate) fn format_pkt_slot_label(slot: usize, use_24h: bool) -> SharedString {
    let slot = slot % 48;
    let hour = slot / 2;
    let half = slot % 2 != 0;
    if use_24h {
        if half {
            SharedString::from(format!("{hour}:30").as_str())
        } else {
            SharedString::from(format!("{hour}h").as_str())
        }
    } else {
        let (h12, suffix) = match hour {
            0 => (12, 'a'),
            1..=11 => (hour, 'a'),
            12 => (12, 'p'),
            h => (h - 12, 'p'),
        };
        if half {
            SharedString::from(format!("{h12}:30{suffix}").as_str())
        } else {
            SharedString::from(format!("{h12}{suffix}").as_str())
        }
    }
}

/// Build the lock-screen packet line graph from 30-min slots with >0 packets.
pub(crate) fn apply_pkt_graph_to_ui(ui: &MetisMeshWindow, pkt_slots: &[u32; 48]) {
    let mut active: alloc::vec::Vec<(usize, u32)> = alloc::vec::Vec::new();
    for (slot, &count) in pkt_slots.iter().enumerate() {
        if count > 0 {
            active.push((slot, count));
        }
    }
    if active.is_empty() {
        ui.set_pkt_graph_img(slint::Image::default());
        ui.set_pkt_points(ModelRc::new(VecModel::default()));
        return;
    }

    let use_24h = ui.get_use_24h();
    let n = active.len();
    if n == 1 {
        let (slot, _) = active[0];
        let pt = PktGraphPoint {
            x_px: 122.0,
            y_px: 10.0,
            label: format_pkt_slot_label(slot, use_24h),
            is_latest: true,
        };
        ui.set_pkt_graph_img(slint::Image::default());
        ui.set_pkt_points(ModelRc::new(VecModel::from(alloc::vec![pt])));
        return;
    }

    let max_c = active.iter().map(|&(_, c)| c).max().unwrap_or(1).max(1);
    let min_c = active.iter().map(|&(_, c)| c).min().unwrap_or(0);
    let x_start: f32 = 14.0;
    let x_end: f32 = 230.0;
    let step = (x_end - x_start) / (n - 1) as f32;
    let label_stride = ((n + 6) / 7).max(1);

    let mut path = alloc::string::String::with_capacity(n * 16);
    let mut points: alloc::vec::Vec<PktGraphPoint> = alloc::vec::Vec::with_capacity(n);
    let mut last_labeled_x: f32 = -100.0;

    for (i, &(slot, c)) in active.iter().enumerate() {
        let x = x_start + step * i as f32;
        let y = if max_c == min_c {
            10.0
        } else {
            23.0 - (c as f32 / max_c as f32) * 19.0
        };
        if i == 0 {
            let _ = core::fmt::write(&mut path, format_args!("M {x:.1} {y:.1}"));
        } else {
            let _ = core::fmt::write(&mut path, format_args!(" L {x:.1} {y:.1}"));
        }
        let is_latest = i + 1 == n;
        let want_label = is_latest || (i % label_stride == 0);
        let label = if want_label && (x - last_labeled_x >= 28.0 || i == 0) {
            last_labeled_x = x;
            format_pkt_slot_label(slot, use_24h)
        } else {
            SharedString::new()
        };
        points.push(PktGraphPoint {
            x_px: x,
            y_px: y,
            label,
            is_latest,
        });
    }

    ui.set_pkt_graph_img(metis_mesh_ui::graph_img::render_polyline_image(
        path.as_str(),
        244,
        28,
        metis_mesh_ui::graph_img::ACCENT_CYAN,
        28,
    ));
    ui.set_pkt_points(ModelRc::new(VecModel::from(points)));
}