//! Lightweight `no_std` NMEA 0183 parser (`GGA` + `RMC`) for the T-Deck Plus GNSS receiver
//! (u-blox MIA-M10Q / Quectel L76K on UART1).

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
        }
    }

    pub fn fix(&self) -> GpsFix {
        self.fix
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
            self.parse_gga(fields)
        } else if tag.ends_with("RMC") {
            self.parse_rmc(fields)
        } else {
            false
        }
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

        self.fix.fix_quality = qual;
        self.fix.satellites = sats;
        self.fix.hdop = hdop;
        if qual > 0 {
            if let (Some(lat), Some(lon)) = (parse_nmea_coord(lat_s, ns), parse_nmea_coord(lon_s, ew)) {
                self.fix.has_fix = true;
                self.fix.lat_deg = lat;
                self.fix.lon_deg = lon;
                self.fix.altitude_m = alt;
            }
        } else {
            self.fix.has_fix = false;
        }
        true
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

        if status == "A" {
            if let (Some(lat), Some(lon)) = (parse_nmea_coord(lat_s, ns), parse_nmea_coord(lon_s, ew)) {
                self.fix.has_fix = true;
                self.fix.lat_deg = lat;
                self.fix.lon_deg = lon;
                self.fix.speed_kmh = speed_knots * 1.852;
                self.fix.course_deg = course;
            }
        } else {
            self.fix.has_fix = false;
        }
        true
    }
}

impl Default for NmeaParser {
    fn default() -> Self {
        Self::new()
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
}
