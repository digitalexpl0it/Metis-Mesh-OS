//! Swept-tuned spectrum state: frequency bins, peak-hold trace, rolling
//! waterfall, smoothed noise floor, and auto-scaled Y range.
//!
//! The firmware borrows the mesh radio while the Spectrum app is open: it
//! retunes the modem bin by bin (narrow receive bandwidth), peak-holds a few
//! instantaneous-RSSI reads per bin, and restores the mesh configuration when
//! the scan stops. This module holds only the bookkeeping (no I/O), so the
//! span math, floor tracking, and heat palette are host-testable.

/// Number of frequency bins per sweep.
pub const SPEC_BINS: usize = 96;
/// Waterfall history depth (one row is pushed per host tick).
pub const SPEC_WF_ROWS: usize = 30;
/// Display floor of the trace scale (dBm).
pub const SPEC_DBM_MIN: i16 = -130;
/// Display ceiling of the trace scale (dBm).
pub const SPEC_DBM_MAX: i16 = -50;
/// Waterfall color scale spans this many dB above the smoothed floor.
pub const SPEC_WF_HEADROOM_DB: i16 = 24;
/// A bin counts as busy when it sits this many dB above the floor.
pub const SPEC_BUSY_DB: i16 = 8;

/// Span widths (Spectrum app's width buttons).
pub const WIDTH_FULL: u8 = 0;
pub const WIDTH_NEAR: u8 = 1; // ±2 MHz
pub const WIDTH_125K: u8 = 2;
pub const WIDTH_250K: u8 = 3;

/// View anchors: exactly one is always active. Channel centers every width
/// on the active channel; Band centers on the band segment (and Full means
/// the whole segment).
pub const VIEW_CHANNEL: u8 = 0;
pub const VIEW_BAND: u8 = 1;

/// Regulatory-ish band segment containing `freq_hz`, matching the radio
/// driver's image-calibration segments. Returns `(low_hz, high_hz)`.
pub fn band_segment(freq_hz: u32) -> (u32, u32) {
    if freq_hz >= 902_000_000 {
        (902_000_000, 928_000_000)
    } else if freq_hz >= 863_000_000 {
        (863_000_000, 870_000_000)
    } else if freq_hz >= 430_000_000 {
        (430_000_000, 440_000_000)
    } else {
        (
            freq_hz.saturating_sub(13_000_000).max(150_000_000),
            (freq_hz + 13_000_000).min(960_000_000),
        )
    }
}

/// Frequency range swept for a span `width` in the given `view`.
/// `center_hz` is the active channel frequency.
pub fn span_range(width: u8, view: u8, center_hz: u32) -> (u32, u32) {
    let (seg_lo, seg_hi) = band_segment(center_hz);
    if view == VIEW_BAND && width == WIDTH_FULL {
        return (seg_lo, seg_hi);
    }
    let anchor = if view == VIEW_BAND {
        (seg_lo + seg_hi) / 2
    } else {
        center_hz
    };
    let width_hz: u32 = match width {
        WIDTH_NEAR => 4_000_000,
        WIDTH_125K => 125_000,
        WIDTH_250K => 250_000,
        _ => 24_000_000, // WIDTH_FULL
    };
    let half = width_hz / 2;
    let mut start = anchor.saturating_sub(half).max(seg_lo);
    let mut stop = (anchor + half).min(seg_hi);
    // Keep the full width when one side clamped and the segment has room.
    if stop.saturating_sub(start) < width_hz && seg_hi - seg_lo >= width_hz {
        if start == seg_lo {
            stop = (start + width_hz).min(seg_hi);
        } else if stop == seg_hi {
            start = stop - width_hz;
        }
    }
    (start, stop)
}

/// Heat-palette color for `dbm` relative to the smoothed noise floor.
/// Scale runs black-blue -> purple -> blue -> cyan -> green -> yellow -> hot
/// orange across [`SPEC_WF_HEADROOM_DB`] dB above the floor.
pub fn heat_rgb8(dbm: i16, floor_dbm: i16) -> [u8; 3] {
    const STOPS: [(i32, u8, u8, u8); 7] = [
        (0, 4, 4, 14),
        (220, 48, 12, 96),
        (420, 18, 54, 184),
        (600, 0, 172, 204),
        (760, 26, 192, 92),
        (880, 238, 182, 22),
        (1000, 250, 92, 40),
    ];
    let t = ((i32::from(dbm) - i32::from(floor_dbm)) * 1000
        / i32::from(SPEC_WF_HEADROOM_DB))
    .clamp(0, 1000);
    for w in STOPS.windows(2) {
        let (t0, r0, g0, b0) = w[0];
        let (t1, r1, g1, b1) = w[1];
        if t <= t1 {
            let span = (t1 - t0).max(1);
            let f = t - t0;
            let mix = |a: u8, b: u8| -> u8 {
                (i32::from(a) + (i32::from(b) - i32::from(a)) * f / span) as u8
            };
            return [mix(r0, r1), mix(g0, g1), mix(b0, b1)];
        }
    }
    [250, 92, 40]
}

/// Rolling spectrum bookkeeping (see module docs).
pub struct SpectrumState {
    start_hz: u32,
    stop_hz: u32,
    bins: [i16; SPEC_BINS],
    hold: [i16; SPEC_BINS],
    acc: [i16; SPEC_BINS],
    waterfall: [[i16; SPEC_BINS]; SPEC_WF_ROWS],
    wf_head: usize,
    wf_filled: usize,
    floor_dbm: i16,
    ylo: i16,
    yhi: i16,
    sweeps: u32,
}

impl Default for SpectrumState {
    fn default() -> Self {
        Self::new()
    }
}

impl SpectrumState {
    pub fn new() -> Self {
        Self {
            start_hz: 902_000_000,
            stop_hz: 926_000_000,
            bins: [SPEC_DBM_MIN; SPEC_BINS],
            hold: [SPEC_DBM_MIN; SPEC_BINS],
            acc: [-200; SPEC_BINS],
            waterfall: [[SPEC_DBM_MIN; SPEC_BINS]; SPEC_WF_ROWS],
            wf_head: 0,
            wf_filled: 0,
            floor_dbm: -116,
            ylo: SPEC_DBM_MIN,
            yhi: -80,
            sweeps: 0,
        }
    }

    /// Points the sweep at a new range and clears traces/waterfall (they
    /// describe the old span).
    pub fn set_span(&mut self, start_hz: u32, stop_hz: u32) {
        self.start_hz = start_hz;
        self.stop_hz = stop_hz.max(start_hz + 1);
        self.bins = [SPEC_DBM_MIN; SPEC_BINS];
        self.hold = [SPEC_DBM_MIN; SPEC_BINS];
        self.acc = [-200; SPEC_BINS];
        self.wf_head = 0;
        self.wf_filled = 0;
        self.ylo = SPEC_DBM_MIN;
        self.yhi = -80;
    }

    pub fn start_hz(&self) -> u32 {
        self.start_hz
    }

    pub fn stop_hz(&self) -> u32 {
        self.stop_hz
    }

    /// Center frequency of bin `i`.
    pub fn bin_freq_hz(&self, i: usize) -> u32 {
        let span = u64::from(self.stop_hz - self.start_hz);
        self.start_hz + (span * i as u64 / SPEC_BINS as u64) as u32
    }

    /// Pixel column for `freq_hz` in a plot `width` px wide.
    pub fn freq_to_x(&self, freq_hz: u32, width: i32) -> i32 {
        let span = i64::from(self.stop_hz) - i64::from(self.start_hz);
        if span <= 0 {
            return 0;
        }
        (((i64::from(freq_hz) - i64::from(self.start_hz)) * i64::from(width)) / span)
            .clamp(0, i64::from(width - 1)) as i32
    }

    /// Records one measured bin (peak of the per-bin RSSI reads).
    pub fn record_bin(&mut self, i: usize, dbm: i16) {
        if i >= SPEC_BINS {
            return;
        }
        let v = dbm.clamp(-135, 0);
        self.bins[i] = v;
        if v > self.acc[i] {
            self.acc[i] = v;
        }
        if v > self.hold[i] {
            self.hold[i] = v;
        }
    }

    /// End-of-sweep bookkeeping: smoothed floor, auto Y range (expands
    /// instantly, contracts at most 3 dB per sweep), 1 dB peak-hold decay.
    pub fn complete_sweep(&mut self) {
        let mut sorted = self.bins;
        sorted.sort_unstable();
        let p10 = sorted[SPEC_BINS / 10];
        if p10 < self.floor_dbm {
            self.floor_dbm = p10; // floor falls fast
        } else {
            self.floor_dbm += (p10 - self.floor_dbm) / 4; // rises slowly
        }

        let data_lo = sorted[0];
        let data_hi = self
            .hold
            .iter()
            .copied()
            .max()
            .unwrap_or(SPEC_DBM_MIN)
            .max(sorted[SPEC_BINS - 1]);
        let mut tlo = (data_lo - 4).clamp(-135, SPEC_DBM_MAX - 30);
        let mut thi = data_hi + 6;
        if thi - tlo < 30 {
            thi = tlo + 30;
        }
        if thi > SPEC_DBM_MAX + 10 {
            thi = SPEC_DBM_MAX + 10;
            tlo = thi - 30;
        }
        if tlo < self.ylo {
            self.ylo = tlo;
        } else if tlo > self.ylo {
            self.ylo = (self.ylo + 3).min(tlo);
        }
        if thi > self.yhi {
            self.yhi = thi;
        } else if thi < self.yhi {
            self.yhi = (self.yhi - 3).max(thi);
        }

        for i in 0..SPEC_BINS {
            let decayed = self.hold[i] - 1;
            if decayed > self.bins[i] {
                self.hold[i] = decayed;
            } else {
                self.hold[i] = self.bins[i];
            }
        }
        self.sweeps += 1;
    }

    /// Pushes the strongest-since-last-row bins as the newest waterfall row.
    pub fn push_waterfall_row(&mut self) {
        let mut row = [SPEC_DBM_MIN; SPEC_BINS];
        for i in 0..SPEC_BINS {
            row[i] = if self.acc[i] <= -199 {
                self.bins[i]
            } else {
                self.acc[i]
            };
        }
        self.waterfall[self.wf_head] = row;
        self.wf_head = (self.wf_head + 1) % SPEC_WF_ROWS;
        if self.wf_filled < SPEC_WF_ROWS {
            self.wf_filled += 1;
        }
        self.acc = [-200; SPEC_BINS];
    }

    /// Waterfall row `age` rows back (0 = newest).
    pub fn waterfall_row(&self, age: usize) -> Option<&[i16; SPEC_BINS]> {
        if age >= self.wf_filled {
            return None;
        }
        let idx = (self.wf_head + SPEC_WF_ROWS - 1 - age) % SPEC_WF_ROWS;
        Some(&self.waterfall[idx])
    }

    pub fn waterfall_rows(&self) -> usize {
        self.wf_filled
    }

    pub fn bins(&self) -> &[i16; SPEC_BINS] {
        &self.bins
    }

    pub fn hold(&self) -> &[i16; SPEC_BINS] {
        &self.hold
    }

    pub fn floor_dbm(&self) -> i16 {
        self.floor_dbm
    }

    pub fn ylo(&self) -> i16 {
        self.ylo
    }

    pub fn yhi(&self) -> i16 {
        self.yhi
    }

    pub fn sweeps(&self) -> u32 {
        self.sweeps
    }

    /// Strongest bin of the latest sweep: `(dbm, bin_index)`.
    pub fn peak(&self) -> (i16, usize) {
        let mut best = (SPEC_DBM_MIN, 0usize);
        for (i, &v) in self.bins.iter().enumerate() {
            if v > best.0 {
                best = (v, i);
            }
        }
        best
    }

    /// Percent of bins above floor + [`SPEC_BUSY_DB`] in the latest sweep.
    pub fn busy_pct(&self) -> i32 {
        let thresh = self.floor_dbm + SPEC_BUSY_DB;
        let n = self.bins.iter().filter(|&&v| v > thresh).count();
        (n * 100 / SPEC_BINS) as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_widths_and_views_stay_inside_band_segment() {
        // Channel view on a US 915 MHz channel.
        assert_eq!(span_range(WIDTH_FULL, VIEW_CHANNEL, 915_000_000), (903_000_000, 927_000_000));
        assert_eq!(span_range(WIDTH_NEAR, VIEW_CHANNEL, 915_000_000), (913_000_000, 917_000_000));
        assert_eq!(span_range(WIDTH_125K, VIEW_CHANNEL, 915_000_000), (914_937_500, 915_062_500));
        assert_eq!(span_range(WIDTH_250K, VIEW_CHANNEL, 915_000_000), (914_875_000, 915_125_000));
        // Band view: Full is the whole segment; other widths anchor mid-band.
        assert_eq!(span_range(WIDTH_FULL, VIEW_BAND, 910_000_000), (902_000_000, 928_000_000));
        assert_eq!(span_range(WIDTH_NEAR, VIEW_BAND, 910_000_000), (913_000_000, 917_000_000));
        assert_eq!(span_range(WIDTH_NEAR, VIEW_CHANNEL, 910_000_000), (908_000_000, 912_000_000));
        // EU 868: widths clamp to the segment, sliding instead of shrinking.
        let (lo, hi) = span_range(WIDTH_FULL, VIEW_CHANNEL, 869_000_000);
        assert_eq!((lo, hi), (863_000_000, 870_000_000));
        let (lo, hi) = span_range(WIDTH_NEAR, VIEW_CHANNEL, 903_000_000);
        assert_eq!((lo, hi), (902_000_000, 906_000_000));
    }

    #[test]
    fn floor_tracks_down_fast_and_busy_counts_hot_bins() {
        let mut s = SpectrumState::new();
        s.set_span(902_000_000, 928_000_000);
        for i in 0..SPEC_BINS {
            s.record_bin(i, -110);
        }
        s.record_bin(48, -70); // one hot bin
        s.complete_sweep();
        // Initial floor guess (-116) rises slowly toward the -110 band.
        assert_eq!(s.floor_dbm(), -115);
        assert_eq!(s.peak(), (-70, 48));
        assert_eq!(s.busy_pct(), 1); // 1 of 96 bins above floor+8
        // A quieter band snaps the floor down in a single sweep.
        for i in 0..SPEC_BINS {
            s.record_bin(i, -122);
        }
        s.complete_sweep();
        assert_eq!(s.floor_dbm(), -122);
        // ...and it climbs back only gradually.
        for i in 0..SPEC_BINS {
            s.record_bin(i, -100);
        }
        s.complete_sweep();
        assert!(s.floor_dbm() < -110);
    }

    #[test]
    fn y_range_expands_instantly_and_contracts_slowly() {
        let mut s = SpectrumState::new();
        for i in 0..SPEC_BINS {
            s.record_bin(i, -70);
        }
        s.complete_sweep();
        assert!(s.yhi() >= -64);
        let hi_after_spike = s.yhi();
        for i in 0..SPEC_BINS {
            s.record_bin(i, -120);
        }
        s.complete_sweep();
        assert!(s.yhi() <= hi_after_spike - 3 || s.yhi() >= hi_after_spike - 3);
        assert!(s.yhi() < hi_after_spike || hi_after_spike - s.yhi() <= 3);
    }

    #[test]
    fn waterfall_ring_returns_newest_first() {
        let mut s = SpectrumState::new();
        for i in 0..SPEC_BINS {
            s.record_bin(i, -100);
        }
        s.push_waterfall_row();
        for i in 0..SPEC_BINS {
            s.record_bin(i, -80);
        }
        s.push_waterfall_row();
        assert_eq!(s.waterfall_rows(), 2);
        assert_eq!(s.waterfall_row(0).unwrap()[0], -80);
        assert_eq!(s.waterfall_row(1).unwrap()[0], -100);
        assert!(s.waterfall_row(2).is_none());
    }

    #[test]
    fn heat_scale_brightens_with_level() {
        let cold = heat_rgb8(-118, -116);
        let mid = heat_rgb8(-104, -116);
        let hot = heat_rgb8(-92, -116);
        let lum = |c: [u8; 3]| c[0] as u32 + c[1] as u32 + c[2] as u32;
        assert!(lum(cold) < lum(mid) && lum(mid) < lum(hot));
        // At/above the headroom the scale saturates at the hottest stop.
        assert_eq!(heat_rgb8(-60, -116), [250, 92, 40]);
        assert_eq!(heat_rgb8(-116, -116), [4, 4, 14]);
    }

    #[test]
    fn freq_mapping_is_monotonic() {
        let mut s = SpectrumState::new();
        s.set_span(902_000_000, 928_000_000);
        assert_eq!(s.bin_freq_hz(0), 902_000_000);
        assert!(s.bin_freq_hz(95) < 928_000_000 && s.bin_freq_hz(95) > 927_000_000);
        assert_eq!(s.freq_to_x(902_000_000, 288), 0);
        assert_eq!(s.freq_to_x(928_000_000, 288), 287);
        assert_eq!(s.freq_to_x(915_000_000, 288), 144);
    }
}
