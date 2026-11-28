//! Wear-leveled, power-cut-safe multi-sector circular log on raw NOR flash.
//!
//! Designed for the internal `storage` partition on the ESP32-S3 (`partitions.csv`).
//! Unlike [`crate::flash_kv::DualSlot`] (which erases one sector on every write),
//! [`FlashRingLog`] appends small 4-byte-aligned records sequentially into erased `0xFF`
//! space across `N` 4 KiB sectors. A sector erase only happens when a full 4 KiB sector
//! fills up, spreading flash wear evenly across all `N` sectors.
//!
//! # On-flash layout
//!
//! Each sector starts with an 8-byte header:
//! ```text
//! magic "MMLG" (4) | gen u32 LE (4)
//! ```
//! Followed by tightly packed 4-byte-aligned records written into erased `0xFF` bytes:
//! ```text
//! len u16 LE (2) | flags u16 LE (2, 0x0001) | crc32 u32 LE (4) | payload[len] | 0xFF pad
//! ```
//!
//! # Power-cut guarantees
//! * Appending never modifies or erases previously written records in the active sector.
//! * An interrupted append leaves either `0xFFFF` (not started) or a CRC mismatch (torn).
//!   On open, valid records before the torn tail are recovered, and the active sector is
//!   marked `dirty` so the next append rotates to a clean sector rather than writing over
//!   torn bytes.
//! * Rotating to the next sector erases only the oldest sector; an interruption mid-erase
//!   or mid-header-write leaves the other `N - 1` sectors intact.
//! * For keyed datasets (such as contacts) where old entries must never be evicted on
//!   wrap-around, [`FlashRingLog::rotate_sector`] lets the caller migrate live entries out
//!   of the next sector to be recycled *before* it is ever erased.

use alloc::vec;
use alloc::vec::Vec;

use crate::crc::crc32;
use crate::flash_kv::{seq_is_newer, FlashIo, KvError, SECTOR_SIZE, WRITE_ALIGN};

const SEC_MAGIC: [u8; 4] = *b"MMLG";
const SEC_HEADER: usize = 8;
const REC_HEADER: usize = 8; // len u16 + flags u16 + crc32 u32
const REC_FLAG_VALID: u16 = 0x0001;
const ERASED_U16: u16 = 0xFFFF;

/// Largest single record payload that fits inside one 4 KiB sector.
pub const MAX_LOG_RECORD: usize = SECTOR_SIZE as usize - SEC_HEADER - REC_HEADER;

/// Summary returned by [`FlashRingLog::scan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlashLogReport {
    /// Total valid records decoded across all sectors (oldest to newest).
    pub records: usize,
    /// Number of valid sectors currently holding data.
    pub valid_sectors: usize,
    /// Non-zero if a torn tail or corrupt record was encountered and skipped.
    pub torn_sectors: usize,
}

/// Multi-sector wear-leveled circular append log on raw NOR flash.
#[derive(Debug, Clone)]
pub struct FlashRingLog {
    base: u32,
    sector_count: u32,
    /// Currently active sector: `(sector_idx, generation, next_write_offset)`.
    active: Option<(u32, u32, usize)>,
    /// True if the active sector ended with non-`0xFF` torn bytes or an I/O error;
    /// forces the next write to rotate into a freshly erased sector.
    dirty: bool,
}

impl FlashRingLog {
    /// Creates a ring log covering `sector_count` contiguous 4 KiB sectors starting at `base`.
    /// `base` must be sector-aligned and `sector_count` must be at least 2.
    pub const fn new(base: u32, sector_count: u32) -> Self {
        assert!(base % SECTOR_SIZE == 0, "FlashRingLog base must be 4 KiB aligned");
        assert!(sector_count >= 2, "FlashRingLog needs at least 2 sectors");
        Self {
            base,
            sector_count,
            active: None,
            dirty: false,
        }
    }

    pub const fn sector_count(&self) -> u32 {
        self.sector_count
    }

    fn sector_addr(&self, idx: u32) -> u32 {
        self.base + idx * SECTOR_SIZE
    }

    /// Scans all sectors (one 4 KiB buffer at a time) and calls `on_record(sector_idx, payload)`
    /// for every CRC-valid record in chronological order (oldest sector to newest sector).
    ///
    /// Also initializes internal cursor state so subsequent [`Self::append`] calls continue
    /// appending in place without rewriting existing data.
    pub fn scan<F, Cb>(
        &mut self,
        flash: &mut F,
        mut on_record: Cb,
    ) -> Result<FlashLogReport, KvError<F::Error>>
    where
        F: FlashIo,
        Cb: FnMut(u32, &[u8]),
    {
        let mut buf = vec![0u8; SECTOR_SIZE as usize];
        // Pass 1: discover valid sector headers and sort oldest -> newest.
        let mut headers: Vec<(u32, u32)> = Vec::new(); // (gen, sector_idx)
        for idx in 0..self.sector_count {
            let mut hdr = [0u8; SEC_HEADER];
            flash
                .read(self.sector_addr(idx), &mut hdr)
                .map_err(KvError::Flash)?;
            if hdr[..4] == SEC_MAGIC {
                let gen = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
                if gen != 0 && gen != u32::MAX {
                    headers.push((gen, idx));
                }
            }
        }

        headers.sort_by(|a, b| {
            if a.0 == b.0 {
                a.1.cmp(&b.1)
            } else if seq_is_newer(a.0, b.0) {
                core::cmp::Ordering::Greater
            } else {
                core::cmp::Ordering::Less
            }
        });

        let mut report = FlashLogReport {
            records: 0,
            valid_sectors: headers.len(),
            torn_sectors: 0,
        };

        let mut last_state: Option<(u32, u32, usize, bool)> = None;

        // Pass 2: stream records from each sector in chronological order.
        for &(gen, idx) in &headers {
            flash
                .read(self.sector_addr(idx), &mut buf)
                .map_err(KvError::Flash)?;
            let (end_off, torn) = scan_sector_records(&buf, |payload| {
                report.records += 1;
                on_record(idx, payload);
            });
            if torn {
                report.torn_sectors += 1;
            }
            last_state = Some((idx, gen, end_off, torn));
        }

        match last_state {
            Some((idx, gen, end_off, torn)) => {
                self.active = Some((idx, gen, end_off));
                self.dirty = torn;
            }
            None => {
                self.active = None;
                self.dirty = false;
            }
        }

        Ok(report)
    }

    /// Returns `true` if appending a payload of `payload_len` bytes will require rotating
    /// to a new sector first.
    pub fn will_rotate(&self, payload_len: usize) -> bool {
        let needed = frame_size(payload_len);
        match self.active {
            None => true,
            Some((_, _, off)) => self.dirty || off + needed > SECTOR_SIZE as usize,
        }
    }

    /// Returns the sector index that will be erased on the *next* rotation.
    pub fn next_erase_sector(&self) -> u32 {
        match self.active {
            Some((idx, _, _)) => (idx + 1) % self.sector_count,
            None => 0,
        }
    }

    /// Explicitly rotates to the next sector (erasing it and writing a fresh header).
    /// Returns `(new_active_sector_idx, lookahead_next_victim_idx)`.
    ///
    /// Used by keyed stores (like contacts) to open a fresh sector and immediately copy
    /// any live records still residing in `lookahead_next_victim_idx` *before* that victim
    /// sector is ever erased on the following rotation.
    pub fn rotate_sector<F: FlashIo>(
        &mut self,
        flash: &mut F,
    ) -> Result<(u32, u32), KvError<F::Error>> {
        let (next_idx, next_gen) = match self.active {
            Some((idx, gen, _)) => {
                let mut g = gen.wrapping_add(1);
                if g == 0 || g == u32::MAX {
                    g = 1;
                }
                ((idx + 1) % self.sector_count, g)
            }
            None => (0, 1),
        };
        let addr = self.sector_addr(next_idx);
        flash.erase_sector(addr).map_err(KvError::Flash)?;
        let mut hdr = [0u8; SEC_HEADER];
        hdr[..4].copy_from_slice(&SEC_MAGIC);
        hdr[4..8].copy_from_slice(&next_gen.to_le_bytes());
        if let Err(e) = flash.write(addr, &hdr) {
            self.dirty = true;
            return Err(KvError::Flash(e));
        }
        self.active = Some((next_idx, next_gen, SEC_HEADER));
        self.dirty = false;
        let lookahead = (next_idx + 1) % self.sector_count;
        Ok((next_idx, lookahead))
    }

    /// Appends `payload` to the active sector (rotating automatically if needed).
    /// Returns the sector index where the record was written.
    pub fn append<F: FlashIo>(
        &mut self,
        flash: &mut F,
        payload: &[u8],
    ) -> Result<u32, KvError<F::Error>> {
        if payload.is_empty() || payload.len() > MAX_LOG_RECORD {
            return Err(KvError::TooLarge {
                len: payload.len(),
                max: MAX_LOG_RECORD,
            });
        }
        if self.will_rotate(payload.len()) {
            self.rotate_sector(flash)?;
        }
        let (idx, gen, off) = match self.active {
            Some(a) => a,
            None => return Err(KvError::TooLarge { len: payload.len(), max: MAX_LOG_RECORD }),
        };
        let frame = encode_frame(payload);
        let addr = self.sector_addr(idx) + off as u32;
        if let Err(e) = flash.write(addr, &frame) {
            self.dirty = true;
            return Err(KvError::Flash(e));
        }
        self.active = Some((idx, gen, off + frame.len()));
        Ok(idx)
    }

    /// Appends `payload` directly into the current active sector without rotating.
    /// Caller must ensure `!self.will_rotate(payload.len())` (e.g. during migration into a
    /// freshly rotated sector). Falls back to normal [`Self::append`] if full.
    pub fn append_in_place<F: FlashIo>(
        &mut self,
        flash: &mut F,
        payload: &[u8],
    ) -> Result<u32, KvError<F::Error>> {
        self.append(flash, payload)
    }

    /// Erases every sector in this ring log and resets cursor state.
    pub fn clear<F: FlashIo>(&mut self, flash: &mut F) -> Result<(), KvError<F::Error>> {
        for idx in 0..self.sector_count {
            flash
                .erase_sector(self.sector_addr(idx))
                .map_err(KvError::Flash)?;
        }
        self.active = None;
        self.dirty = false;
        Ok(())
    }
}

const fn align4(n: usize) -> usize {
    (n + (WRITE_ALIGN - 1)) & !(WRITE_ALIGN - 1)
}

const fn frame_size(payload_len: usize) -> usize {
    REC_HEADER + align4(payload_len)
}

fn encode_frame(payload: &[u8]) -> Vec<u8> {
    let total = frame_size(payload.len());
    let mut out = Vec::with_capacity(total);
    let len_le = (payload.len() as u16).to_le_bytes();
    let flags_le = REC_FLAG_VALID.to_le_bytes();
    out.extend_from_slice(&len_le);
    out.extend_from_slice(&flags_le);
    // Placeholder for CRC32, computed over [len_le, flags_le, payload].
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(payload);
    // Compute CRC over len+flags+payload without allocating a second buffer.
    let mut crc_input = Vec::with_capacity(4 + payload.len());
    crc_input.extend_from_slice(&len_le);
    crc_input.extend_from_slice(&flags_le);
    crc_input.extend_from_slice(payload);
    let crc = crc32(&crc_input);
    out[4..8].copy_from_slice(&crc.to_le_bytes());
    while out.len() < total {
        out.push(0xFF);
    }
    out
}

/// Scans a single 4 KiB sector buffer starting after `SEC_HEADER`.
/// Returns `(next_write_offset, has_torn_tail)`.
fn scan_sector_records(sector: &[u8], mut on_record: impl FnMut(&[u8])) -> (usize, bool) {
    let mut pos = SEC_HEADER;
    while pos + REC_HEADER <= sector.len() {
        let len = u16::from_le_bytes([sector[pos], sector[pos + 1]]);
        let flags = u16::from_le_bytes([sector[pos + 2], sector[pos + 3]]);
        if len == ERASED_U16 && flags == ERASED_U16 {
            // Check that the remainder of the sector is cleanly erased (all 0xFF).
            let torn = sector[pos..].iter().any(|&b| b != 0xFF);
            return (pos, torn);
        }
        let len_usize = usize::from(len);
        if len_usize == 0 || len_usize > MAX_LOG_RECORD || flags != REC_FLAG_VALID {
            return (pos, true);
        }
        let total = frame_size(len_usize);
        if pos + total > sector.len() {
            return (pos, true);
        }
        let stored_crc = u32::from_le_bytes([
            sector[pos + 4],
            sector[pos + 5],
            sector[pos + 6],
            sector[pos + 7],
        ]);
        let payload = &sector[pos + REC_HEADER..pos + REC_HEADER + len_usize];
        let mut crc_input = Vec::with_capacity(4 + len_usize);
        crc_input.extend_from_slice(&sector[pos..pos + 4]);
        crc_input.extend_from_slice(payload);
        if crc32(&crc_input) != stored_crc {
            return (pos, true);
        }
        on_record(payload);
        pos += total;
    }
    // Check if any leftover tail bytes (< REC_HEADER) are non-0xFF.
    let torn = sector[pos..].iter().any(|&b| b != 0xFF);
    (pos, torn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    struct RamFlash {
        mem: Vec<u8>,
        fail_after: Option<usize>,
    }

    impl RamFlash {
        fn new(sectors: usize) -> Self {
            Self {
                mem: vec![0xFF; sectors * SECTOR_SIZE as usize],
                fail_after: None,
            }
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct PowerCut;

    impl FlashIo for RamFlash {
        type Error = PowerCut;

        fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), PowerCut> {
            let o = offset as usize;
            buf.copy_from_slice(&self.mem[o..o + buf.len()]);
            Ok(())
        }

        fn erase_sector(&mut self, offset: u32) -> Result<(), PowerCut> {
            let o = offset as usize;
            for b in &mut self.mem[o..o + SECTOR_SIZE as usize] {
                *b = 0xFF;
            }
            Ok(())
        }

        fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), PowerCut> {
            let o = offset as usize;
            if let Some(left) = self.fail_after.as_mut() {
                if *left == 0 {
                    self.fail_after = None;
                    let half = (data.len() / 2).max(1);
                    for (dst, src) in self.mem[o..o + half].iter_mut().zip(&data[..half]) {
                        *dst &= *src;
                    }
                    return Err(PowerCut);
                }
                *left -= 1;
            }
            for (dst, src) in self.mem[o..o + data.len()].iter_mut().zip(data) {
                *dst &= *src;
            }
            Ok(())
        }
    }

    fn collect_all(log: &mut FlashRingLog, flash: &mut RamFlash) -> (Vec<Vec<u8>>, FlashLogReport) {
        let mut out = Vec::new();
        let report = log.scan(flash, |_, p| out.push(p.to_vec())).unwrap();
        (out, report)
    }

    #[test]
    fn empty_flash_scans_zero_records() {
        let mut flash = RamFlash::new(4);
        let mut log = FlashRingLog::new(0, 4);
        let (recs, report) = collect_all(&mut log, &mut flash);
        assert!(recs.is_empty());
        assert_eq!(report, FlashLogReport { records: 0, valid_sectors: 0, torn_sectors: 0 });
    }

    #[test]
    fn append_and_reload_preserves_order_across_reboots() {
        let mut flash = RamFlash::new(4);
        {
            let mut log = FlashRingLog::new(0, 4);
            log.scan(&mut flash, |_, _| {}).unwrap();
            log.append(&mut flash, b"alpha").unwrap();
            log.append(&mut flash, b"beta-123").unwrap();
            log.append(&mut flash, b"gamma").unwrap();
        }
        let mut log = FlashRingLog::new(0, 4);
        let (recs, report) = collect_all(&mut log, &mut flash);
        assert_eq!(report.records, 3);
        assert_eq!(report.torn_sectors, 0);
        assert_eq!(recs, vec![b"alpha".to_vec(), b"beta-123".to_vec(), b"gamma".to_vec()]);
        // Append after reboot continues in the same sector without rotating.
        let sec = log.append(&mut flash, b"delta").unwrap();
        assert_eq!(sec, 0);
        let (recs2, _) = collect_all(&mut log, &mut flash);
        assert_eq!(recs2.len(), 4);
        assert_eq!(recs2[3], b"delta");
    }

    #[test]
    fn multi_sector_wraparound_keeps_newest_records_in_order() {
        let mut flash = RamFlash::new(4);
        let mut log = FlashRingLog::new(0, 4);
        log.scan(&mut flash, |_, _| {}).unwrap();
        // ~1000-byte records -> 4 per sector -> 16 total across 4 sectors; write 30 to wrap twice.
        for i in 0..30u32 {
            let mut payload = vec![0u8; 980];
            let tag = format!("rec-{i:02}");
            payload[..tag.len()].copy_from_slice(tag.as_bytes());
            log.append(&mut flash, &payload).unwrap();
        }
        let mut reopened = FlashRingLog::new(0, 4);
        let (recs, report) = collect_all(&mut reopened, &mut flash);
        assert_eq!(report.valid_sectors, 4);
        assert_eq!(report.torn_sectors, 0);
        assert!(recs.len() >= 12);
        // Verify newest record is rec-29 and ordering is strictly increasing.
        let last_tag = core::str::from_utf8(&recs.last().unwrap()[..6]).unwrap();
        assert_eq!(last_tag, "rec-29");
        let first_idx: u32 = core::str::from_utf8(&recs[0][4..6]).unwrap().parse().unwrap();
        for (offset, rec) in recs.iter().enumerate() {
            let expected = format!("rec-{:02}", first_idx + offset as u32);
            assert_eq!(&rec[..6], expected.as_bytes());
        }
    }

    #[test]
    fn power_cut_mid_append_recovers_earlier_and_rotates_on_next_write() {
        let mut flash = RamFlash::new(4);
        {
            let mut log = FlashRingLog::new(0, 4);
            log.scan(&mut flash, |_, _| {}).unwrap();
            log.append(&mut flash, b"safe-1").unwrap();
            log.append(&mut flash, b"safe-2").unwrap();
            flash.fail_after = Some(0);
            assert_eq!(
                log.append(&mut flash, b"torn-payload-lost-to-power"),
                Err(KvError::Flash(PowerCut))
            );
        }
        // Reboot & recover: safe-1 and safe-2 must survive; torn sector reported.
        let mut log = FlashRingLog::new(0, 4);
        let (recs, report) = collect_all(&mut log, &mut flash);
        assert_eq!(report.torn_sectors, 1);
        assert_eq!(recs, vec![b"safe-1".to_vec(), b"safe-2".to_vec()]);
        // Next append must rotate to sector 1 instead of writing onto the torn tail of sector 0.
        let sec = log.append(&mut flash, b"after-reboot").unwrap();
        assert_eq!(sec, 1);
        let mut verify = FlashRingLog::new(0, 4);
        let (recs2, _) = collect_all(&mut verify, &mut flash);
        assert_eq!(
            recs2,
            vec![b"safe-1".to_vec(), b"safe-2".to_vec(), b"after-reboot".to_vec()]
        );
    }

    #[test]
    fn lookahead_migration_never_loses_old_live_entry_on_wrap() {
        // Simulate a 4-sector contact log where contact #0 is never updated again while
        // noisy contacts #1..#50 wrap the ring multiple times.
        let mut flash = RamFlash::new(4);
        let mut log = FlashRingLog::new(0, 4);
        log.scan(&mut flash, |_, _| {}).unwrap();

        let mut live: Vec<(u8, Vec<u8>, u32)> = Vec::new(); // (key, payload, sector)
        let write_entry = |log: &mut FlashRingLog,
                           flash: &mut RamFlash,
                           live: &mut Vec<(u8, Vec<u8>, u32)>,
                           key: u8,
                           payload: Vec<u8>| {
            if log.will_rotate(payload.len()) {
                let (new_sec, lookahead) = log.rotate_sector(flash).unwrap();
                // Migrate any live entries whose latest copy sits in `lookahead` into `new_sec`.
                for entry in live.iter_mut() {
                    if entry.2 == lookahead {
                        let s = log.append_in_place(flash, &entry.1).unwrap();
                        assert_eq!(s, new_sec);
                        entry.2 = s;
                    }
                }
            }
            let sec = log.append(flash, &payload).unwrap();
            if let Some(existing) = live.iter_mut().find(|e| e.0 == key) {
                existing.1 = payload;
                existing.2 = sec;
            } else {
                live.push((key, payload, sec));
            }
        };

        // Write precious favorite contact #0 once at the very beginning.
        let mut fav = vec![0u8; 500];
        fav[0] = 0;
        write_entry(&mut log, &mut flash, &mut live, 0, fav.clone());

        // Hammer 40 updates to noisy contact #1 (over 5 full ring wraps).
        for round in 1..=40u8 {
            let mut noisy = vec![round; 500];
            noisy[0] = 1;
            write_entry(&mut log, &mut flash, &mut live, 1, noisy);
        }

        // Reboot and replay from flash: BOTH favorite #0 and latest noisy #1 must be present!
        let mut reopened = FlashRingLog::new(0, 4);
        let (recs, _) = collect_all(&mut reopened, &mut flash);
        let has_fav = recs.iter().any(|r| r[0] == 0);
        let latest_noisy = recs.iter().rev().find(|r| r[0] == 1).unwrap()[1];
        assert!(has_fav, "favorite entry #0 must survive wrap-around via migration");
        assert_eq!(latest_noisy, 40);
    }

    #[test]
    fn empty_and_oversized_records_are_rejected() {
        let mut flash = RamFlash::new(2);
        let mut log = FlashRingLog::new(0, 2);
        assert!(matches!(log.append(&mut flash, b""), Err(KvError::TooLarge { .. })));
        let big = vec![1u8; MAX_LOG_RECORD + 1];
        assert!(matches!(log.append(&mut flash, &big), Err(KvError::TooLarge { .. })));
    }
}
