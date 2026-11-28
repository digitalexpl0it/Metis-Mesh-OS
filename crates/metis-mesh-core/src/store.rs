//! Crash-safe bulk storage on top of a plain blob device (the microSD card).
//!
//! The microSD card is FAT, and `embedded-sdmmc` has no rename, so there is no atomic
//! temp-file-then-rename commit. Two mechanisms cover the two access patterns:
//!
//! * [`AtomicBlob`]: small whole-file state (for example, a calibration record). Kept in
//!   two generation files, `A` and `B`. Each commit overwrites the file that does *not*
//!   hold the newest valid record. A power cut tears only the file being written, so a
//!   load returns the old or the new contents, never a mix.
//!
//! * [`SegmentedLog`]: append-only history (chat, contacts, battery). Records are framed
//!   with a CRC and appended in place. The log rotates between two segment files. A torn
//!   tail from an interrupted append is detected on open, and the log then starts a fresh
//!   segment rather than rewriting the damaged one.
//!
//! [`MemStore`] implements the same contract in RAM with power-cut injection, so every
//! guarantee above has a host test.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use crate::crc::crc32;
use crate::flash_kv::seq_is_newer;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// No medium is present (for example, the microSD card was removed).
    NoMedium,
    /// The medium reported an I/O failure.
    Io,
    /// The medium has no space left for the write.
    Full,
    /// The name is not a valid 8.3-style name for this backend.
    BadName,
}

/// A device that stores named blobs. Writes are **not** atomic on their own.
pub trait BlobStore {
    /// Returns `Ok(None)` when the blob does not exist.
    fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>, StoreError>;

    /// Replaces the contents of `name`. An interruption may leave it torn. Use
    /// [`AtomicBlob`] for crash-safe commits.
    fn write(&mut self, name: &str, data: &[u8]) -> Result<(), StoreError>;

    /// Appends `data` to `name`, creating it if missing. An interruption may leave a torn
    /// tail. [`SegmentedLog`] detects and recovers from that.
    fn append(&mut self, name: &str, data: &[u8]) -> Result<(), StoreError>;

    /// Removes `name`. Missing blobs are not an error.
    fn remove(&mut self, name: &str) -> Result<(), StoreError>;
}

// ---------------------------------------------------------------------------
// Generation records (AtomicBlob)
// ---------------------------------------------------------------------------

const GEN_MAGIC: [u8; 4] = *b"MMGN";
const GEN_HEADER: usize = 4 + 4 + 4;
const GEN_TRAILER: usize = 4;

/// Encodes one generation record.
pub fn encode_generation(gen: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(GEN_HEADER + payload.len() + GEN_TRAILER);
    out.extend_from_slice(&GEN_MAGIC);
    out.extend_from_slice(&gen.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    let crc = crc32(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// Returns `(gen, payload)` if `bytes` is exactly one complete, CRC-valid generation record.
pub fn decode_generation(bytes: &[u8]) -> Option<(u32, Vec<u8>)> {
    if bytes.len() < GEN_HEADER + GEN_TRAILER || bytes[..4] != GEN_MAGIC {
        return None;
    }
    let gen = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    let body_end = GEN_HEADER.checked_add(len)?;
    let end = body_end.checked_add(GEN_TRAILER)?;
    if end != bytes.len() {
        // Trailing bytes mean the record is not the whole file: treat as invalid.
        return None;
    }
    let stored = u32::from_le_bytes([
        bytes[body_end],
        bytes[body_end + 1],
        bytes[body_end + 2],
        bytes[body_end + 3],
    ]);
    if crc32(&bytes[..body_end]) != stored {
        return None;
    }
    Some((gen, bytes[GEN_HEADER..body_end].to_vec()))
}

/// A whole-file blob kept in two generation files. See the module docs for the guarantees.
pub struct AtomicBlob<'a, S: BlobStore> {
    store: &'a mut S,
    names: [&'a str; 2],
}

impl<'a, S: BlobStore> AtomicBlob<'a, S> {
    /// `a` and `b` are the two generation file names (for example `BATTA.BIN`, `BATTB.BIN`).
    pub fn new(store: &'a mut S, a: &'a str, b: &'a str) -> Self {
        Self { store, names: [a, b] }
    }

    /// Returns the newest complete payload, or `None` if neither file holds a valid record.
    pub fn load(&mut self) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.newest()?.map(|(_, _, payload)| payload))
    }

    /// Atomically (in the sense of the module docs) replaces the blob. Returns the generation written.
    pub fn commit(&mut self, payload: &[u8]) -> Result<u32, StoreError> {
        let (target, gen) = match self.newest()? {
            Some((slot, gen, _)) => (1 - slot, gen.wrapping_add(1)),
            None => (0, 1),
        };
        let record = encode_generation(gen, payload);
        self.store.write(self.names[usize::from(target)], &record)?;
        Ok(gen)
    }

    /// Removes both generations.
    pub fn remove(&mut self) -> Result<(), StoreError> {
        self.store.remove(self.names[0])?;
        self.store.remove(self.names[1])
    }

    fn newest(&mut self) -> Result<Option<(u8, u32, Vec<u8>)>, StoreError> {
        let mut best: Option<(u8, u32, Vec<u8>)> = None;
        for slot in 0..2u8 {
            let Some(bytes) = self.store.read(self.names[usize::from(slot)])? else {
                continue;
            };
            if let Some((gen, payload)) = decode_generation(&bytes) {
                let newer = best.as_ref().map_or(true, |(_, g, _)| seq_is_newer(gen, *g));
                if newer {
                    best = Some((slot, gen, payload));
                }
            }
        }
        Ok(best)
    }
}

// ---------------------------------------------------------------------------
// Framed records and segmented append-only logs
// ---------------------------------------------------------------------------

/// Frame header size: `u32` length + `u32` CRC.
pub const FRAME_HEADER: usize = 8;

/// Appends one framed record to `out`.
pub fn frame_record(payload: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32(payload).to_le_bytes());
    out.extend_from_slice(payload);
}

/// Result of scanning a framed byte stream.
#[derive(Debug, PartialEq, Eq)]
pub struct Scan<'a> {
    pub records: Vec<&'a [u8]>,
    /// Bytes after the last valid record (a torn or corrupt tail). Zero for a clean stream.
    pub discarded_bytes: usize,
}

/// Parses every valid frame from the start of `data`. Scanning stops at the first frame
/// whose length runs past the end or whose CRC does not match. That frame and everything
/// after it count as discarded.
pub fn scan_records(data: &[u8]) -> Scan<'_> {
    let mut records = Vec::new();
    let mut pos = 0;
    while pos + FRAME_HEADER <= data.len() {
        let len = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let crc = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]);
        let start = pos + FRAME_HEADER;
        let Some(end) = start.checked_add(len) else { break };
        if end > data.len() {
            break;
        }
        let payload = &data[start..end];
        if crc32(payload) != crc {
            break;
        }
        records.push(payload);
        pos = end;
    }
    Scan {
        records,
        discarded_bytes: data.len() - pos,
    }
}

/// Segment header: magic + generation number. Lets the log tell which segment is newest.
const SEG_MAGIC: [u8; 4] = *b"MMSG";
pub const SEG_HEADER: usize = 8;

pub fn segment_header(gen: u32) -> [u8; SEG_HEADER] {
    let mut h = [0u8; SEG_HEADER];
    h[..4].copy_from_slice(&SEG_MAGIC);
    h[4..].copy_from_slice(&gen.to_le_bytes());
    h
}

/// Returns `(gen, body)` if the segment starts with a valid header.
pub fn parse_segment(bytes: &[u8]) -> Option<(u32, &[u8])> {
    if bytes.len() < SEG_HEADER || bytes[..4] != SEG_MAGIC {
        return None;
    }
    let gen = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    Some((gen, &bytes[SEG_HEADER..]))
}

/// What [`SegmentedLog::open`] found on the medium. Shown in boot logs and the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenReport {
    pub records: usize,
    /// Bytes discarded from a torn tail. A non-zero value means the log rotated on open.
    pub discarded_bytes: usize,
}

/// Append-only log of framed records, spread over two segment files that rotate.
///
/// Guarantees:
/// * Each record carries its own CRC. Reads never return a corrupt record.
/// * Appends never rewrite existing data, so the cost is one small write per record.
/// * When the active segment reaches `max_segment_bytes`, the other segment is recycled.
///   That bounds disk use to roughly `2 * max_segment_bytes` and keeps the newest history.
/// * A torn tail is never appended to: the next open starts a new segment instead.
pub struct SegmentedLog<'a, S: BlobStore> {
    store: &'a mut S,
    names: [&'a str; 2],
    max_segment_bytes: usize,
    /// Index of the active segment, its generation, and its byte length on the medium.
    active: Option<(usize, u32, usize)>,
    /// Set when an append failed, so the next append rotates instead of extending a
    /// possibly torn segment.
    dirty: bool,
    records: Vec<Vec<u8>>,
}

impl<'a, S: BlobStore> SegmentedLog<'a, S> {
    pub fn new(store: &'a mut S, a: &'a str, b: &'a str, max_segment_bytes: usize) -> Self {
        Self {
            store,
            names: [a, b],
            max_segment_bytes: max_segment_bytes.max(SEG_HEADER + FRAME_HEADER + 1),
            active: None,
            dirty: false,
            records: Vec::new(),
        }
    }

    /// Reads both segments, oldest first, and recovers the active segment. Call once at boot.
    pub fn open(&mut self) -> Result<OpenReport, StoreError> {
        // (gen, slot index, valid records, discarded tail bytes)
        let mut segments: Vec<(u32, usize, Vec<Vec<u8>>, usize)> = Vec::new();
        let mut tail: Vec<(usize, u32, usize)> = Vec::new();
        for idx in 0..2usize {
            let Some(bytes) = self.store.read(self.names[idx])? else {
                continue;
            };
            let Some((gen, body)) = parse_segment(&bytes) else {
                continue;
            };
            let scan = scan_records(body);
            let recs: Vec<Vec<u8>> = scan.records.iter().map(|r| r.to_vec()).collect();
            let valid_len = SEG_HEADER + (body.len() - scan.discarded_bytes);
            tail.push((idx, gen, valid_len));
            segments.push((gen, idx, recs, scan.discarded_bytes));
        }

        segments.sort_by(|a, b| {
            if seq_is_newer(a.0, b.0) {
                core::cmp::Ordering::Greater
            } else if a.0 == b.0 {
                core::cmp::Ordering::Equal
            } else {
                core::cmp::Ordering::Less
            }
        });

        self.records.clear();
        let mut report = OpenReport {
            records: 0,
            discarded_bytes: 0,
        };
        for (_, _, recs, discarded) in &segments {
            self.records.extend(recs.iter().cloned());
            report.discarded_bytes += discarded;
        }
        report.records = self.records.len();

        // Continue appending to the newest segment only if it is intact. Otherwise leave
        // `active` unset so the next append starts a fresh segment after the newest one.
        self.active = match segments.last() {
            Some((gen, idx, _, 0)) => {
                let len = tail.iter().find(|t| t.0 == *idx).map_or(SEG_HEADER, |t| t.2);
                Some((*idx, *gen, len))
            }
            _ => None,
        };
        self.dirty = self.active.is_none() && !segments.is_empty();
        Ok(report)
    }

    /// Records currently held, oldest first (as of the last `open` or `append`).
    pub fn records(&self) -> &[Vec<u8>] {
        &self.records
    }

    /// The underlying store. Used for fault injection in tests and for diagnostics.
    pub fn store_mut(&mut self) -> &mut S {
        self.store
    }

    /// Appends a record. On error the record may or may not be durable. The next append
    /// rotates to a new segment so it never extends a torn tail.
    pub fn append(&mut self, payload: &[u8]) -> Result<(), StoreError> {
        let mut frame = Vec::with_capacity(FRAME_HEADER + payload.len());
        frame_record(payload, &mut frame);

        let needs_rotate = match self.active {
            None => true,
            Some((_, _, len)) => self.dirty || len + frame.len() > self.max_segment_bytes,
        };
        if needs_rotate {
            self.rotate()?;
        }

        let (idx, _, _) = self.active.ok_or(StoreError::Io)?;
        if let Err(e) = self.store.append(self.names[idx], &frame) {
            self.dirty = true;
            return Err(e);
        }
        if let Some((_, _, len)) = self.active.as_mut() {
            *len += frame.len();
        }
        self.records.push(payload.to_vec());
        Ok(())
    }

    /// Starts a new segment in the slot that is not newest, recycling its old contents.
    fn rotate(&mut self) -> Result<(), StoreError> {
        let (idx, gen) = match self.active {
            Some((idx, gen, _)) => (1 - idx, gen.wrapping_add(1)),
            None => {
                // Nothing active yet: use the slot holding the older segment, if any.
                match self.newest_segment_gen()? {
                    Some((newest_idx, gen)) => (1 - newest_idx, gen.wrapping_add(1)),
                    None => (0, 1),
                }
            }
        };
        self.store.write(self.names[idx], &segment_header(gen))?;
        self.active = Some((idx, gen, SEG_HEADER));
        self.dirty = false;
        Ok(())
    }

    fn newest_segment_gen(&mut self) -> Result<Option<(usize, u32)>, StoreError> {
        let mut best: Option<(usize, u32)> = None;
        for idx in 0..2usize {
            let Some(bytes) = self.store.read(self.names[idx])? else {
                continue;
            };
            if let Some((gen, _)) = parse_segment(&bytes) {
                if best.map_or(true, |(_, g)| seq_is_newer(gen, g)) {
                    best = Some((idx, gen));
                }
            }
        }
        Ok(best)
    }
}

/// In-memory [`BlobStore`] for host tests and the simulator.
#[derive(Default)]
pub struct MemStore {
    blobs: BTreeMap<String, Vec<u8>>,
    /// Number of further writes or appends that succeed before one fails. `None` never fails.
    fail_after: Option<usize>,
}

impl MemStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Simulates a power cut on the write after `successful_writes` more writes. The failing
    /// operation lands only its first half, the same as a torn sector on real media.
    pub fn fail_write_after(&mut self, successful_writes: usize) {
        self.fail_after = Some(successful_writes);
    }

    pub fn names(&self) -> Vec<String> {
        self.blobs.keys().cloned().collect()
    }

    /// Consumes one unit of the failure budget. Returns `Some(torn_prefix_len)` when this
    /// operation should fail.
    fn take_failure(&mut self, data_len: usize) -> Option<usize> {
        let left = self.fail_after.as_mut()?;
        if *left == 0 {
            self.fail_after = None;
            return Some(data_len / 2);
        }
        *left -= 1;
        None
    }
}

impl BlobStore for MemStore {
    fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.blobs.get(name).cloned())
    }

    fn write(&mut self, name: &str, data: &[u8]) -> Result<(), StoreError> {
        if let Some(torn) = self.take_failure(data.len()) {
            self.blobs.insert(String::from(name), data[..torn].to_vec());
            return Err(StoreError::Io);
        }
        self.blobs.insert(String::from(name), data.to_vec());
        Ok(())
    }

    fn append(&mut self, name: &str, data: &[u8]) -> Result<(), StoreError> {
        let torn = self.take_failure(data.len());
        let blob = self.blobs.entry(String::from(name)).or_default();
        match torn {
            Some(n) => {
                blob.extend_from_slice(&data[..n]);
                Err(StoreError::Io)
            }
            None => {
                blob.extend_from_slice(data);
                Ok(())
            }
        }
    }

    fn remove(&mut self, name: &str) -> Result<(), StoreError> {
        self.blobs.remove(name);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const A: &str = "LOGA.BIN";
    const B: &str = "LOGB.BIN";

    fn payloads(log: &SegmentedLog<'_, MemStore>) -> Vec<Vec<u8>> {
        log.records().to_vec()
    }

    #[test]
    fn frames_round_trip() {
        let mut buf = Vec::new();
        frame_record(b"alpha", &mut buf);
        frame_record(b"", &mut buf);
        frame_record(b"gamma", &mut buf);
        let scan = scan_records(&buf);
        assert_eq!(scan.records, vec![&b"alpha"[..], &b""[..], &b"gamma"[..]]);
        assert_eq!(scan.discarded_bytes, 0);
    }

    #[test]
    fn torn_tail_is_discarded_but_earlier_records_survive() {
        let mut buf = Vec::new();
        frame_record(b"one", &mut buf);
        frame_record(b"two", &mut buf);
        let good_len = buf.len();
        frame_record(b"three", &mut buf);
        buf.truncate(buf.len() - 2); // power cut mid-append
        let scan = scan_records(&buf);
        assert_eq!(scan.records, vec![&b"one"[..], &b"two"[..]]);
        assert_eq!(scan.discarded_bytes, buf.len() - good_len);
    }

    #[test]
    fn corrupt_payload_stops_the_scan() {
        let mut buf = Vec::new();
        frame_record(b"one", &mut buf);
        frame_record(b"two", &mut buf);
        let idx = FRAME_HEADER + 3 + FRAME_HEADER; // first payload byte of "two"
        buf[idx] ^= 0xFF;
        let scan = scan_records(&buf);
        assert_eq!(scan.records, vec![&b"one"[..]]);
        assert!(scan.discarded_bytes > 0);
    }

    #[test]
    fn generation_record_rejects_trailing_bytes_and_bad_crc() {
        let mut rec = encode_generation(7, b"payload");
        assert_eq!(decode_generation(&rec), Some((7, b"payload".to_vec())));
        let mut padded = rec.clone();
        padded.push(0xFF);
        assert_eq!(decode_generation(&padded), None);
        let last = rec.len() - 1;
        rec[last] ^= 1;
        assert_eq!(decode_generation(&rec), None);
    }

    #[test]
    fn atomic_blob_round_trips_and_alternates_generations() {
        let mut store = MemStore::new();
        let mut blob = AtomicBlob::new(&mut store, A, B);
        assert_eq!(blob.load().unwrap(), None);
        assert_eq!(blob.commit(b"v1").unwrap(), 1);
        assert_eq!(blob.commit(b"v2").unwrap(), 2);
        assert_eq!(blob.commit(b"v3").unwrap(), 3);
        assert_eq!(blob.load().unwrap(), Some(b"v3".to_vec()));
    }

    #[test]
    fn power_cut_during_commit_keeps_the_previous_generation() {
        let mut store = MemStore::new();
        AtomicBlob::new(&mut store, A, B).commit(b"stable").unwrap();
        store.fail_write_after(0);
        assert_eq!(
            AtomicBlob::new(&mut store, A, B).commit(b"torn-update"),
            Err(StoreError::Io)
        );
        assert_eq!(
            AtomicBlob::new(&mut store, A, B).load().unwrap(),
            Some(b"stable".to_vec())
        );
        // The next successful commit overwrites the torn file and recovers normally.
        assert_eq!(AtomicBlob::new(&mut store, A, B).commit(b"after").unwrap(), 2);
        assert_eq!(
            AtomicBlob::new(&mut store, A, B).load().unwrap(),
            Some(b"after".to_vec())
        );
    }

    #[test]
    fn log_appends_across_reopen() {
        let mut store = MemStore::new();
        {
            let mut log = SegmentedLog::new(&mut store, A, B, 1024);
            log.open().unwrap();
            log.append(b"one").unwrap();
            log.append(b"two").unwrap();
        }
        let mut log = SegmentedLog::new(&mut store, A, B, 1024);
        let report = log.open().unwrap();
        assert_eq!(report, OpenReport { records: 2, discarded_bytes: 0 });
        log.append(b"three").unwrap();
        assert_eq!(payloads(&log), vec![b"one".to_vec(), b"two".to_vec(), b"three".to_vec()]);
    }

    #[test]
    fn log_rotates_and_keeps_the_newest_history() {
        let mut store = MemStore::new();
        // Each frame is 8 + 4 = 12 bytes; a segment holds header (8) + 2 frames (24) = 32.
        let mut log = SegmentedLog::new(&mut store, A, B, 32);
        log.open().unwrap();
        for i in 0u8..6 {
            log.append(&[b'r', b'0' + i, b'x', b'x']).unwrap();
        }
        let mut reopened = SegmentedLog::new(&mut store, A, B, 32);
        reopened.open().unwrap();
        let kept = payloads(&reopened);
        // Two segments of two records each: only the newest four survive, in order.
        assert_eq!(kept.len(), 4);
        assert_eq!(kept.last().unwrap(), &vec![b'r', b'5', b'x', b'x']);
        assert_eq!(kept.first().unwrap(), &vec![b'r', b'2', b'x', b'x']);
    }

    #[test]
    fn torn_append_is_recovered_by_rotating_not_by_extending() {
        let mut store = MemStore::new();
        {
            let mut log = SegmentedLog::new(&mut store, A, B, 1024);
            log.open().unwrap();
            log.append(b"first").unwrap();
            log.store_mut().fail_write_after(0);
            assert_eq!(log.append(b"torn"), Err(StoreError::Io));
            // Still in this session: the next append must not extend the torn segment.
            log.append(b"second").unwrap();
        }
        let mut log = SegmentedLog::new(&mut store, A, B, 1024);
        let report = log.open().unwrap();
        // The torn bytes sit in the older segment, which the next rotation recycles. They
        // are reported but never parsed, and the active segment is intact.
        assert!(report.discarded_bytes > 0);
        assert_eq!(payloads(&log), vec![b"first".to_vec(), b"second".to_vec()]);
    }

    #[test]
    fn reboot_after_torn_tail_reports_and_starts_a_fresh_segment() {
        let mut store = MemStore::new();
        {
            let mut log = SegmentedLog::new(&mut store, A, B, 1024);
            log.open().unwrap();
            log.append(b"keep").unwrap();
            log.store_mut().fail_write_after(0);
            let _ = log.append(b"lost-to-power-cut");
        }
        let mut log = SegmentedLog::new(&mut store, A, B, 1024);
        let report = log.open().unwrap();
        assert!(report.discarded_bytes > 0);
        assert_eq!(payloads(&log), vec![b"keep".to_vec()]);
        log.append(b"after-reboot").unwrap();
        let mut again = SegmentedLog::new(&mut store, A, B, 1024);
        again.open().unwrap();
        assert_eq!(payloads(&again), vec![b"keep".to_vec(), b"after-reboot".to_vec()]);
    }
}
