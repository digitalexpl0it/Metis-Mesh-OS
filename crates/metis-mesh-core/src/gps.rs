//! Lightweight `no_std` NMEA 0183 parser (`GGA` + `RMC` + `GSA` + `GSV`) for the T-Deck Plus
//! GNSS receiver (u-blox MIA-M10Q / Quectel L76K on UART1).

/// Maximum satellites tracked simultaneously on the live skyplot radar.
pub const MAX_SKYPLOT_SATS: usize = 24;

/// One tracked GNSS satellite parsed from `$xxGSV` and cross-referenced with `$xxGSA`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SatInfo {
    /// PRN / SV ID (e.g. 1..=32 GPS, 65..=96 GLONASS, 1..=36 Galileo, etc.).
    pub prn: u16,
    /// Elevation in degrees above the horizon (`0..=90`, 90 = directly overhead).
    pub elev_deg: u8,
    /// Azimuth in degrees clockwise from true North (`0..=359`).
    pub azim_deg: u16,
    /// Signal-to-noise ratio (C/N0) in dB-Hz (`0` = no carrier lock).
    pub snr_db: u8,
    /// True when this satellite is actively used in the current navigation fix (`$xxGSA`).
    pub used_in_fix: bool,
    /// Constellation ID: 0 = GPS, 1 = GLONASS, 2 = Galileo, 3 = BeiDou, 4 = Other.
    pub constellation: u8,
}

/// Fixed-size snapshot of visible GNSS satellites for the skyplot radar (no heap allocation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpsSkyplot {
    pub count: u8,
    pub in_view: u8,
    pub in_use: u8,
    pub sats: [SatInfo; MAX_SKYPLOT_SATS],
}

impl Default for GpsSkyplot {
    fn default() -> Self {
        Self::new()
    }
}

impl GpsSkyplot {
    pub const fn new() -> Self {
        Self {
            count: 0,
            in_view: 0,
            in_use: 0,
            sats: [SatInfo {
                prn: 0,
                elev_deg: 0,
                azim_deg: 0,
                snr_db: 0,
                used_in_fix: false,
                constellation: 0,
            }; MAX_SKYPLOT_SATS],
        }
    }

    pub fn satellites(&self) -> &[SatInfo] {
        &self.sats[..(self.count as usize).min(MAX_SKYPLOT_SATS)]
    }
}

/// Converts satellite `(elev_deg, azim_deg)` to `(x, y)` pixel coordinates inside a square
/// skyplot radar centered at `(center_px, center_px)` with horizon radius `radius_px`.
///
/// - `elev_deg = 90` (zenith) maps to `(center_px, center_px)`.
/// - `elev_deg = 0` (horizon) maps to distance `radius_px` from center.
/// - `azim_deg = 0` is North (top), `90` is East (right), `180` is South (bottom), `270` is West (left).
pub fn skyplot_xy(elev_deg: u8, azim_deg: u16, center_px: f32, radius_px: f32) -> (f32, f32) {
    let r = radius_px * f32::from(90u8.saturating_sub(elev_deg.min(90))) / 90.0;
    let a = azim_deg % 360;
    let sin_a = sin_deg_approx(a);
    let cos_a = sin_deg_approx((a + 90) % 360);
    (center_px + r * sin_a, center_px - r * cos_a)
}

/// Fast `no_std` sine approximation for integer degrees `0..360` (Bhaskara I, max error < 0.002).
fn sin_deg_approx(deg: u16) -> f32 {
    let d = deg % 360;
    let (sign, x) = if d <= 180 {
        (1.0_f32, f32::from(d))
    } else {
        (-1.0_f32, f32::from(d - 180))
    };
    let num = 4.0 * x * (180.0 - x);
    let den = 40_500.0 - x * (180.0 - x);
    sign * (num / den)
}

/// Snapshot of the latest GNSS fix decoded from NMEA sentences.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GpsFix {
    pub has_fix: bool,
    /// NMEA fix quality: 0 = invalid, 1 = GPS fix, 2 = DGPS fix.
    pub fix_quality: u8,
    pub satellites: u8,
    pub hdop: f32,
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub altitude_m: f32,
    pub speed_kmh: f32,
    pub course_deg: f32,
    /// UTC Unix epoch seconds parsed from `RMC` (`HHMMSS` + `DDMMYY`), when available.
    pub utc_unix_secs: Option<u32>,
}

impl GpsFix {
    /// Convert `(lat_deg, lon_deg)` to MeshCore's `1e-6` degree integer representation.
    pub fn location_e6(&self) -> Option<(i32, i32)> {
        if !self.has_fix {
            return None;
        }
        Some((
            (self.lat_deg * 1_000_000.0) as i32,
            (self.lon_deg * 1_000_000.0) as i32,
        ))
    }
}

/// Incremental byte-by-byte NMEA 0183 parser with `*XX` XOR checksum verification.
pub struct NmeaParser {
    buf: [u8; 128],
    len: usize,
    in_sentence: bool,
    fix: GpsFix,
    skyplot: GpsSkyplot,
    skyplot_dirty: bool,
    /// PRNs reported as actively used in the current epoch's `$xxGSA` sentences.
    gsa_used_prns: [u16; MAX_SKYPLOT_SATS],
    gsa_used_count: usize,
    /// At least one `$xxGGA` has been parsed. `GGA` is authoritative for fix quality and
    /// satellite count, so once seen, `RMC` alone can no longer declare a fix.
    gga_seen: bool,
    /// At least one `$xxRMC` has been parsed.
    rmc_seen: bool,
    /// Latest `$xxRMC` status was `A` (valid). Only meaningful when `rmc_seen` is true.
    rmc_active: bool,
    /// A position was decoded from the latest sentence that reported one.
    position_known: bool,
}

impl NmeaParser {
    pub const fn new() -> Self {
        Self {
            buf: [0u8; 128],
            len: 0,
            in_sentence: false,
            fix: GpsFix {
                has_fix: false,
                fix_quality: 0,
                satellites: 0,
                hdop: 0.0,
                lat_deg: 0.0,
                lon_deg: 0.0,
                altitude_m: 0.0,
                speed_kmh: 0.0,
                course_deg: 0.0,
                utc_unix_secs: None,
            },
            skyplot: GpsSkyplot::new(),
            skyplot_dirty: false,
            gsa_used_prns: [0; MAX_SKYPLOT_SATS],
            gsa_used_count: 0,
            gga_seen: false,
            rmc_seen: false,
            rmc_active: false,
            position_known: false,
        }
    }

    /// Whether a `$xxGGA` sentence has been decoded (the sentence that carries fix quality and
    /// satellite count).
    pub fn gga_seen(&self) -> bool {
        self.gga_seen
    }

    pub fn fix(&self) -> GpsFix {
        self.fix
    }

    pub fn skyplot(&self) -> GpsSkyplot {
        self.skyplot
    }

    /// Returns `Some(GpsSkyplot)` once per completed `$xxGSV` sequence (or `$xxGSA` update),
    /// clearing the dirty flag so callers only refresh UI models when satellite positions change.
    pub fn take_skyplot_if_updated(&mut self) -> Option<GpsSkyplot> {
        if self.skyplot_dirty {
            self.skyplot_dirty = false;
            Some(self.skyplot)
        } else {
            None
        }
    }

    /// Feed a single UART byte. Returns `Some(GpsFix)` whenever a valid `GGA` or `RMC`
    /// sentence updates the fix state.
    pub fn push_byte(&mut self, b: u8) -> Option<GpsFix> {
        if b == b'$' {
            self.len = 0;
            self.in_sentence = true;
            return None;
        }
        if !self.in_sentence {
            return None;
        }
        if b == b'\r' || b == b'\n' {
            self.in_sentence = false;
            let n = self.len;
            self.len = 0;
            if n > 6 {
                let mut tmp = [0u8; 128];
                tmp[..n].copy_from_slice(&self.buf[..n]);
                if let Ok(line) = core::str::from_utf8(&tmp[..n]) {
                    if self.parse_sentence(line) {
                        return Some(self.fix);
                    }
                }
            }
            return None;
        }
        if self.len < self.buf.len() {
            self.buf[self.len] = b;
            self.len += 1;
        } else {
            self.in_sentence = false;
            self.len = 0;
        }
        None
    }

    /// Parse a single NMEA sentence body (without leading `$` or trailing `\r\n`).
    pub fn parse_sentence(&mut self, line: &str) -> bool {
        let (body, checksum_hex) = match line.split_once('*') {
            Some(pair) => pair,
            None => return false,
        };
        if checksum_hex.len() < 2 {
            return false;
        }
        let expected = match u8::from_str_radix(&checksum_hex[..2], 16) {
            Ok(v) => v,
            Err(_) => return false,
        };
        let actual = body.bytes().fold(0u8, |acc, b| acc ^ b);
        if actual != expected {
            return false;
        }

        let mut fields = body.split(',');
        let tag = fields.next().unwrap_or("");
        if tag.ends_with("GGA") {
            // New fix epoch: reset GSA active-PRN accumulator so stale PRNs don't linger.
            self.gsa_used_count = 0;
            self.parse_gga(fields)
        } else if tag.ends_with("RMC") {
            self.parse_rmc(fields)
        } else if tag.ends_with("GSA") {
            self.parse_gsa(fields);
            false
        } else if tag.ends_with("GSV") {
            let constellation = constellation_from_talker(tag);
            self.parse_gsv(constellation, fields);
            false
        } else {
            false
        }
    }

    fn parse_gsa<'a>(&mut self, mut f: impl Iterator<Item = &'a str>) {
        let _mode = f.next();
        let _fix_type = f.next();
        // Fields 3..=14 are up to 12 active PRNs used in the navigation solution.
        for _ in 0..12 {
            let Some(tok) = f.next() else { break };
            if let Ok(prn) = tok.parse::<u16>() {
                if prn > 0 && !self.is_prn_in_gsa(prn) && self.gsa_used_count < MAX_SKYPLOT_SATS {
                    self.gsa_used_prns[self.gsa_used_count] = prn;
                    self.gsa_used_count += 1;
                }
            }
        }
        // Refresh `used_in_fix` flags on already-parsed skyplot entries.
        let mut in_use = 0u8;
        let count = (self.skyplot.count as usize).min(MAX_SKYPLOT_SATS);
        for i in 0..count {
            let used = self.is_prn_in_gsa(self.skyplot.sats[i].prn);
            self.skyplot.sats[i].used_in_fix = used;
            if used {
                in_use = in_use.saturating_add(1);
            }
        }
        self.skyplot.in_use = in_use;
    }

    fn parse_gsv<'a>(&mut self, constellation: u8, mut f: impl Iterator<Item = &'a str>) {
        let num_msgs: u8 = f.next().unwrap_or("0").parse().unwrap_or(0);
        let msg_num: u8 = f.next().unwrap_or("0").parse().unwrap_or(0);
        let _sats_in_view_constellation: u8 = f.next().unwrap_or("0").parse().unwrap_or(0);
        if num_msgs == 0 || msg_num == 0 || msg_num > num_msgs {
            return;
        }

        // Start of a new GSV sequence for this constellation: evict stale entries for it.
        if msg_num == 1 {
            let mut write_idx = 0usize;
            let count = (self.skyplot.count as usize).min(MAX_SKYPLOT_SATS);
            for read_idx in 0..count {
                if self.skyplot.sats[read_idx].constellation != constellation {
                    self.skyplot.sats[write_idx] = self.skyplot.sats[read_idx];
                    write_idx += 1;
                }
            }
            self.skyplot.count = write_idx as u8;
        }

        // Up to 4 satellite tuples (PRN, elevation, azimuth, SNR) per GSV sentence.
        for _ in 0..4 {
            let Some(prn_s) = f.next() else { break };
            let Some(elev_s) = f.next() else { break };
            let Some(azim_s) = f.next() else { break };
            let snr_s = f.next().unwrap_or("");
            let Ok(prn) = prn_s.parse::<u16>() else { continue };
            let Ok(elev) = elev_s.parse::<u8>() else { continue };
            let Ok(azim) = azim_s.parse::<u16>() else { continue };
            if prn == 0 || elev > 90 {
                continue;
            }
            let snr: u8 = snr_s.parse().unwrap_or(0);
            let used = self.is_prn_in_gsa(prn);
            let info = SatInfo {
                prn,
                elev_deg: elev,
                azim_deg: azim % 360,
                snr_db: snr,
                used_in_fix: used,
                constellation,
            };

            let count = (self.skyplot.count as usize).min(MAX_SKYPLOT_SATS);
            if let Some(slot) = self.skyplot.sats[..count]
                .iter_mut()
                .find(|s| s.prn == prn && s.constellation == constellation)
            {
                *slot = info;
            } else if count < MAX_SKYPLOT_SATS {
                self.skyplot.sats[count] = info;
                self.skyplot.count = (count + 1) as u8;
            }
        }

        let count = (self.skyplot.count as usize).min(MAX_SKYPLOT_SATS);
        self.skyplot.in_view = count as u8;
        self.skyplot.in_use = self.skyplot.sats[..count]
            .iter()
            .filter(|s| s.used_in_fix)
            .count() as u8;

        if msg_num == num_msgs {
            self.skyplot_dirty = true;
        }
    }

    fn is_prn_in_gsa(&self, prn: u16) -> bool {
        self.gsa_used_prns[..self.gsa_used_count].contains(&prn)
    }

    fn parse_gga<'a>(&mut self, mut f: impl Iterator<Item = &'a str>) -> bool {
        let _utc = f.next();
        let lat_s = f.next().unwrap_or("");
        let ns = f.next().unwrap_or("");
        let lon_s = f.next().unwrap_or("");
        let ew = f.next().unwrap_or("");
        let qual: u8 = f.next().unwrap_or("0").parse().unwrap_or(0);
        let sats: u8 = f.next().unwrap_or("0").parse().unwrap_or(0);
        let hdop: f32 = f.next().unwrap_or("0").parse().unwrap_or(0.0);
        let alt: f32 = f.next().unwrap_or("0").parse().unwrap_or(0.0);

        self.gga_seen = true;
        self.fix.fix_quality = qual;
        self.fix.satellites = sats;
        self.fix.hdop = hdop;
        self.position_known = false;
        if qual > 0 {
            if let (Some(lat), Some(lon)) = (parse_nmea_coord(lat_s, ns), parse_nmea_coord(lon_s, ew)) {
                self.fix.lat_deg = lat;
                self.fix.lon_deg = lon;
                self.fix.altitude_m = alt;
                self.position_known = true;
            }
        }
        self.refresh_has_fix();
        true
    }

    /// Recomputes `has_fix` from every sentence seen so far. A fix needs all of:
    /// - `GGA` quality > 0 (when `GGA` is in use),
    /// - `RMC` status `A` (when `RMC` is in use),
    /// - a decoded position.
    ///
    /// This keeps `has_fix`, `satellites`, and the position consistent even when the receiver
    /// interleaves `RMC` and `GGA` sentences that disagree about the epoch.
    fn refresh_has_fix(&mut self) {
        let rmc_ok = !self.rmc_seen || self.rmc_active;
        let gga_ok = !self.gga_seen || self.fix.fix_quality > 0;
        self.fix.has_fix = rmc_ok && gga_ok && self.position_known;
    }

    fn parse_rmc<'a>(&mut self, mut f: impl Iterator<Item = &'a str>) -> bool {
        let utc_s = f.next().unwrap_or("");
        let status = f.next().unwrap_or("");
        let lat_s = f.next().unwrap_or("");
        let ns = f.next().unwrap_or("");
        let lon_s = f.next().unwrap_or("");
        let ew = f.next().unwrap_or("");
        let speed_knots: f32 = f.next().unwrap_or("0").parse().unwrap_or(0.0);
        let course: f32 = f.next().unwrap_or("0").parse().unwrap_or(0.0);
        let date_s = f.next().unwrap_or("");

        if let Some(unix) = parse_nmea_utc_date(utc_s, date_s) {
            if unix >= 1_700_000_000 {
                self.fix.utc_unix_secs = Some(unix);
            }
        }

        self.rmc_seen = true;
        self.rmc_active = status == "A";
        if self.rmc_active {
            self.fix.speed_kmh = speed_knots * 1.852;
            self.fix.course_deg = course;
            // Position from RMC is used only when it is valid; GGA still gates `has_fix`
            // when present, so a GGA "no fix" epoch cannot be overridden by RMC.
            if let (Some(lat), Some(lon)) = (parse_nmea_coord(lat_s, ns), parse_nmea_coord(lon_s, ew)) {
                self.fix.lat_deg = lat;
                self.fix.lon_deg = lon;
                self.position_known = true;
            }
        }
        self.refresh_has_fix();
        true
    }
}

impl Default for NmeaParser {
    fn default() -> Self {
        Self::new()
    }
}

/// Maps a 2-letter NMEA talker prefix (`GP`, `GL`, `GA`, `GB`/`BD`, `GN`) to a constellation ID.
fn constellation_from_talker(tag: &str) -> u8 {
    if tag.starts_with("GP") {
        0
    } else if tag.starts_with("GL") {
        1
    } else if tag.starts_with("GA") {
        2
    } else if tag.starts_with("GB") || tag.starts_with("BD") {
        3
    } else {
        4
    }
}

/// Convert NMEA `ddmm.mmmm` / `dddmm.mmmm` + hemisphere (`N`/`S`/`E`/`W`) to decimal degrees.
fn parse_nmea_coord(raw: &str, hemi: &str) -> Option<f64> {
    if raw.is_empty() {
        return None;
    }
    let dot = raw.find('.')?;
    if dot < 3 {
        return None;
    }
    let deg_digits = dot - 2;
    let deg: f64 = raw[..deg_digits].parse().ok()?;
    let min: f64 = raw[deg_digits..].parse().ok()?;
    let mut val = deg + (min / 60.0);
    if hemi == "S" || hemi == "W" {
        val = -val;
    }
    Some(val)
}

/// Converts civil date (`year`, `month` 1..=12, `day` 1..=31) to days since 1970-01-01
/// (Howard Hinnant's algorithm).
fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parses an HTTP `Date:` value (IMF-fixdate, `Sun, 20 Dec 2026 17:14:05 GMT`, any case)
/// into Unix seconds. Returns `None` for other formats or out-of-range fields.
#[inline(never)]
pub fn parse_http_date(value: &str) -> Option<u32> {
    // After "Sun, " the layout is fixed: "20 Dec 2026 17:14:05 GMT".
    let v = value.trim().as_bytes();
    let comma = v.iter().position(|&b| b == b',')?;
    let f = v.get(comma + 2..comma + 22)?;
    let num = |r: core::ops::Range<usize>| -> Option<u32> {
        f[r].iter().try_fold(0u32, |acc, &b| {
            b.is_ascii_digit().then(|| acc * 10 + u32::from(b - b'0'))
        })
    };
    const MONTHS: &[u8; 36] = b"janfebmaraprmayjunjulaugsepoctnovdec";
    let mon = [f[3] | 0x20, f[4] | 0x20, f[5] | 0x20];
    let month = MONTHS.chunks_exact(3).position(|m| m == mon)? as u8 + 1;
    if f[2] != b' ' || f[6] != b' ' || f[11] != b' ' || f[14] != b':' || f[17] != b':' {
        return None;
    }
    let (day, year) = (num(0..2)?, num(7..11)?);
    let (h, m, s) = (num(12..14)?, num(15..17)?, num(18..20)?);
    if !(1..=31).contains(&day) || year < 1970 || h > 23 || m > 59 || s > 60 {
        return None;
    }
    let days = days_from_civil(year as i32, month, day as u8);
    u32::try_from(days * 86_400 + i64::from(h * 3600 + m * 60 + s)).ok()
}

/// Parses NMEA `HHMMSS[.ss]` + `DDMMYY` into UTC Unix epoch seconds.
fn parse_nmea_utc_date(utc: &str, date: &str) -> Option<u32> {
    if utc.len() < 6 || date.len() < 6 {
        return None;
    }
    let hour: u32 = utc[0..2].parse().ok()?;
    let min: u32 = utc[2..4].parse().ok()?;
    let sec: u32 = utc[4..6].parse().ok()?;
    let day: u8 = date[0..2].parse().ok()?;
    let month: u8 = date[2..4].parse().ok()?;
    let yy: i32 = date[4..6].parse().ok()?;
    if hour > 23 || min > 59 || sec > 60 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let year = 2000 + yy;
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let secs = days * 86_400 + i64::from(hour) * 3_600 + i64::from(min) * 60 + i64::from(sec);
    u32::try_from(secs).ok()
}

/// Extracts a UTC offset in seconds from a timezone label such as
/// `"America/Los_Angeles (UTC-8)"`, `"UTC+5:30"`, `"America/Los_Angeles"`, or `"PST"`.
pub fn parse_tz_offset_secs(tz: &str) -> i32 {
    if let Some(idx) = tz.find("UTC") {
        let rest = tz[idx + 3..].trim_start();
        if let Some((sign, rest)) = match rest.as_bytes().first() {
            Some(b'+') => Some((1i32, &rest[1..])),
            Some(b'-') => Some((-1i32, &rest[1..])),
            _ => None,
        } {
            let mut hours: i32 = 0;
            let mut mins: i32 = 0;
            let mut bytes = rest.as_bytes().iter().peekable();
            while let Some(&&b) = bytes.peek() {
                if b.is_ascii_digit() {
                    hours = hours * 10 + i32::from(b - b'0');
                    bytes.next();
                } else {
                    break;
                }
            }
            if bytes.peek() == Some(&&b':') {
                bytes.next();
                while let Some(&&b) = bytes.peek() {
                    if b.is_ascii_digit() {
                        mins = mins * 10 + i32::from(b - b'0');
                        bytes.next();
                    } else {
                        break;
                    }
                }
            }
            return sign * (hours.clamp(0, 14) * 3600 + mins.clamp(0, 59) * 60);
        }
    }
    // Fallback for IANA / short labels without an explicit `UTC±H` suffix.
    let low = tz.to_ascii_lowercase();
    if low.contains("los_angeles") || low.contains("pacific") || low == "pst" {
        -8 * 3600
    } else if low == "pdt" || low.contains("denver") || low.contains("mountain") || low == "mst" {
        -7 * 3600
    } else if low.contains("chicago") || low.contains("central") || low == "cst" {
        -6 * 3600
    } else if low.contains("new_york") || low.contains("eastern") || low == "est" {
        -5 * 3600
    } else if low.contains("anchorage") {
        -9 * 3600
    } else if low.contains("honolulu") {
        -10 * 3600
    } else if low.contains("berlin") || low.contains("paris") {
        3600
    } else if low.contains("athens") {
        2 * 3600
    } else if low.contains("dubai") {
        4 * 3600
    } else if low.contains("kolkata") {
        5 * 3600 + 30 * 60
    } else if low.contains("tokyo") {
        9 * 3600
    } else if low.contains("sydney") {
        10 * 3600
    } else if low.contains("auckland") {
        12 * 3600
    } else {
        0
    }
}

/// Converts Unix epoch seconds + timezone offset (seconds) into `(year, month, day, hour, minute)`.
pub fn unix_to_civil(unix_secs: u32, tz_offset_secs: i32) -> (i32, u8, u8, u8, u8) {
    let local = i64::from(unix_secs) + i64::from(tz_offset_secs);
    let days = local.div_euclid(86_400);
    let sod = local.rem_euclid(86_400) as u32;
    let hour = (sod / 3_600) as u8;
    let minute = ((sod % 3_600) / 60) as u8;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = i64::from(yoe) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    (year, m as u8, d as u8, hour, minute)
}

/// Formats a Unix timestamp into local `"HH:MM"` (24h) or `"H:MM AM/PM"` (12h).
pub fn format_time_hm(unix_secs: u32, tz_offset_secs: i32, use_24h: bool) -> alloc::string::String {
    let (_, _, _, hour, minute) = unix_to_civil(unix_secs, tz_offset_secs);
    if use_24h {
        alloc::format!("{hour:02}:{minute:02}")
    } else {
        let (h12, suffix) = match hour {
            0 => (12, "AM"),
            1..=11 => (hour, "AM"),
            12 => (12, "PM"),
            _ => (hour - 12, "PM"),
        };
        alloc::format!("{h12}:{minute:02} {suffix}")
    }
}

/// Formats a Unix timestamp into a lock-screen date such as `"Nov 28, 2026"`.
pub fn format_date_long(unix_secs: u32, tz_offset_secs: i32) -> alloc::string::String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (year, month, day, _, _) = unix_to_civil(unix_secs, tz_offset_secs);
    let m = MONTHS.get(usize::from(month.saturating_sub(1))).copied().unwrap_or("Jan");
    alloc::format!("{m} {day}, {year}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_dates() {
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        // 2026-12-20 17:14:05 UTC
        assert_eq!(parse_http_date("Sun, 20 Dec 2026 17:14:05 GMT"), Some(1_797_786_845));
        assert_eq!(parse_http_date(" sun, 20 dec 2026 17:14:05 gmt"), Some(1_797_786_845));
        assert_eq!(parse_http_date("Sun, 29 Feb 2032 23:59:59 GMT"), Some(1_961_711_999));
        assert_eq!(parse_http_date("Sunday, 20-Dec-26 17:14:05 GMT"), None);
        assert_eq!(parse_http_date("Sun, 20 Dex 2026 17:14:05 GMT"), None);
        assert_eq!(parse_http_date("Sun, 20 Dec 2026 24:00:00 GMT"), None);
        assert_eq!(parse_http_date("garbage"), None);
    }

    #[test]
    fn parses_rmc_utc_date_and_formats_local_time() {
        let mut p = NmeaParser::new();
        // 2026-11-28 19:57:00 UTC -> 11:57 AM in UTC-8
        let body = "GNRMC,195700.00,A,3403.13200,N,11814.62200,W,0.5,90.0,281126,,,A";
        let cs = body.bytes().fold(0u8, |acc, b| acc ^ b);
        let rmc = alloc::format!("${body}*{cs:02X}\r\n");
        let mut got = None;
        for &b in rmc.as_bytes() {
            if let Some(f) = p.push_byte(b) {
                got = Some(f);
            }
        }
        let unix = got.unwrap().utc_unix_secs.expect("RMC UTC time");
        let tz = parse_tz_offset_secs("America/Los_Angeles (UTC-8)");
        assert_eq!(tz, -8 * 3600);
        assert_eq!(format_time_hm(unix, tz, false), "11:57 AM");
        assert_eq!(format_time_hm(unix, tz, true), "11:57");
        assert_eq!(format_date_long(unix, tz), "Nov 28, 2026");
    }

    #[test]
    fn every_settings_timezone_label_maps_to_its_offset() {
        // Must match the picker list in settings_view.slint (tz-list).
        let cases: &[(&str, i32)] = &[
            ("America/Los_Angeles (UTC-8)", -8 * 3600),
            ("America/Denver (UTC-7)", -7 * 3600),
            ("America/Chicago (UTC-6)", -6 * 3600),
            ("America/New_York (UTC-5)", -5 * 3600),
            ("America/Anchorage (UTC-9)", -9 * 3600),
            ("Pacific/Honolulu (UTC-10)", -10 * 3600),
            ("UTC / GMT (UTC+0)", 0),
            ("Europe/London (UTC+0)", 0),
            ("Europe/Berlin (UTC+1)", 3600),
            ("Europe/Athens (UTC+2)", 2 * 3600),
            ("Asia/Dubai (UTC+4)", 4 * 3600),
            ("Asia/Kolkata (UTC+5:30)", 5 * 3600 + 30 * 60),
            ("Asia/Tokyo (UTC+9)", 9 * 3600),
            ("Australia/Sydney (UTC+10)", 10 * 3600),
            ("Pacific/Auckland (UTC+12)", 12 * 3600),
        ];
        for (label, expected) in cases {
            assert_eq!(parse_tz_offset_secs(label), *expected, "label {label}");
        }
    }

    #[test]
    fn parses_valid_gngga_and_gnrmc_sentences() {
        let mut p = NmeaParser::new();
        let body = "GNGGA,181530.00,3403.13200,N,11814.62200,W,1,09,0.92,89.4,M,-34.0,M,,";
        let cs = body.bytes().fold(0u8, |acc, b| acc ^ b);
        let gga = alloc::format!("${body}*{cs:02X}\r\n");
        let mut got = None;
        for &b in gga.as_bytes() {
            if let Some(f) = p.push_byte(b) {
                got = Some(f);
            }
        }
        let f = got.expect("valid GGA fix");
        assert!(f.has_fix);
        assert_eq!(f.satellites, 9);
        assert!((f.lat_deg - 34.0522).abs() < 0.001);
        assert!((f.lon_deg - (-118.2437)).abs() < 0.001);
        assert!((f.altitude_m - 89.4).abs() < 0.1);
    }

    #[test]
    fn rejects_bad_checksum() {
        let mut p = NmeaParser::new();
        let bad = b"$GNGGA,181530.00,3403.13200,N,11814.62200,W,1,09,0.92,89.4,M,-34.0,M,,*00\r\n";
        for &b in bad {
            assert!(p.push_byte(b).is_none());
        }
        assert!(!p.fix().has_fix);
    }

    #[test]
    fn rmc_valid_cannot_declare_a_fix_when_gga_reports_none() {
        let mut p = NmeaParser::new();
        // GGA: no fix, zero satellites. RMC: status A (time-only / stale validity).
        feed_nmea(&mut p, "GNGGA,181530.00,,,,,0,00,99.99,,M,,M,,");
        feed_nmea(&mut p, "GNRMC,181530.00,A,3403.13200,N,11814.62200,W,0.5,90.0,281126,,,A");
        assert!(!p.fix().has_fix);
        assert_eq!(p.fix().satellites, 0);

        feed_nmea(&mut p, "GNGGA,181531.00,3403.13200,N,11814.62200,W,1,09,0.92,89.4,M,-34.0,M,,");
        assert!(p.fix().has_fix);
        assert_eq!(p.fix().satellites, 9);
    }

    #[test]
    fn rmc_void_clears_an_established_gga_fix() {
        let mut p = NmeaParser::new();
        feed_nmea(&mut p, "GNGGA,181530.00,3403.13200,N,11814.62200,W,1,09,0.92,89.4,M,-34.0,M,,");
        assert!(p.fix().has_fix);
        feed_nmea(&mut p, "GNRMC,181532.00,V,,,,,,,281126,,,N");
        assert!(!p.fix().has_fix);
        feed_nmea(&mut p, "GNRMC,181533.00,A,3403.13200,N,11814.62200,W,0.5,90.0,281126,,,A");
        assert!(p.fix().has_fix);
    }

    #[test]
    fn gga_no_fix_epoch_clears_has_fix_without_a_stale_position() {
        let mut p = NmeaParser::new();
        feed_nmea(&mut p, "GNGGA,181530.00,3403.13200,N,11814.62200,W,1,09,0.92,89.4,M,-34.0,M,,");
        feed_nmea(&mut p, "GNGGA,181531.00,,,,,0,00,99.99,,M,,M,,");
        assert!(!p.fix().has_fix);
        assert_eq!(p.fix().satellites, 0);
        assert!(p.gga_seen());
    }

    fn feed_nmea(p: &mut NmeaParser, body: &str) {
        let cs = body.bytes().fold(0u8, |acc, b| acc ^ b);
        let sentence = alloc::format!("${body}*{cs:02X}\r\n");
        for &b in sentence.as_bytes() {
            let _ = p.push_byte(b);
        }
    }

    #[test]
    fn parses_multi_constellation_gsv_and_gsa_into_skyplot() {
        let mut p = NmeaParser::new();
        // GSA marks PRNs 10 and 23 (GPS) + 71 (GLONASS) as used in the fix.
        feed_nmea(&mut p, "GNGSA,A,3,10,23,,,,,,,,,,,1.8,0.9,1.5,1");
        feed_nmea(&mut p, "GNGSA,A,3,71,,,,,,,,,,,,1.8,0.9,1.5,2");
        // Two-part GPGSV + single-part GLGSV.
        feed_nmea(&mut p, "GPGSV,2,1,05,10,65,045,42,14,20,180,25,23,40,310,38,27,10,250,");
        assert!(p.take_skyplot_if_updated().is_none(), "not complete until msg 2/2");
        feed_nmea(&mut p, "GPGSV,2,2,05,31,80,090,30");
        let sky1 = p.take_skyplot_if_updated().expect("skyplot updated on msg 2/2");
        assert_eq!(sky1.in_view, 5);
        assert_eq!(sky1.in_use, 2);

        feed_nmea(&mut p, "GLGSV,1,1,01,71,50,120,35");
        let sky2 = p.take_skyplot_if_updated().expect("skyplot updated with GLONASS");
        assert_eq!(sky2.in_view, 6);
        assert_eq!(sky2.in_use, 3);
        let gl = sky2.satellites().iter().find(|s| s.prn == 71).unwrap();
        assert_eq!(gl.constellation, 1);
        assert!(gl.used_in_fix);
        assert_eq!(gl.elev_deg, 50);
        assert_eq!(gl.azim_deg, 120);
        assert_eq!(gl.snr_db, 35);

        // Next GPGSV seq replaces GPS entries without wiping GLONASS.
        feed_nmea(&mut p, "GPGSV,1,1,01,10,70,050,44");
        let sky3 = p.take_skyplot_if_updated().expect("updated GPS seq");
        assert_eq!(sky3.in_view, 2);
        assert!(sky3.satellites().iter().any(|s| s.prn == 71));
    }

    #[test]
    fn skyplot_xy_maps_cardinal_directions_and_zenith() {
        let (cx, cy) = skyplot_xy(90, 0, 48.0, 40.0);
        assert!((cx - 48.0).abs() < 0.1 && (cy - 48.0).abs() < 0.1);

        let (nx, ny) = skyplot_xy(0, 0, 48.0, 40.0);
        assert!((nx - 48.0).abs() < 0.2 && (ny - 8.0).abs() < 0.2);

        let (ex, ey) = skyplot_xy(0, 90, 48.0, 40.0);
        assert!((ex - 88.0).abs() < 0.2 && (ey - 48.0).abs() < 0.2);

        let (sx, sy) = skyplot_xy(0, 180, 48.0, 40.0);
        assert!((sx - 48.0).abs() < 0.2 && (sy - 88.0).abs() < 0.2);

        let (wx, wy) = skyplot_xy(0, 270, 48.0, 40.0);
        assert!((wx - 8.0).abs() < 0.2 && (wy - 48.0).abs() < 0.2);
    }
}
