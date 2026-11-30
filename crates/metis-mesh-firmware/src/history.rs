//! Battery history (`DATA/BATTA.LOG`, `DATA/BATTB.LOG`).
//!
//! History is written to the internal LittleFS volume first, so it works with no microSD card.
//! When `save_to_sd` is enabled and a card is mounted, every sample is mirrored to the card too.
//! Both stores use the same [`SegmentedLog`] layout, so each record is CRC-checked and a power
//! cut mid-write costs at most that one sample. Old history is recycled once both segments fill.
//!
//! The log is reopened on each append rather than kept across loop iterations. It is small
//! (two 32 KiB segments), so a reopen costs a few tens of milliseconds every 10 minutes.

use alloc::vec::Vec;

use embassy_time::Duration;
use metis_mesh_core::battery::{compute_stats, graph_path, BatterySample, BatteryStats};
use metis_mesh_core::flash_kv::seq_is_newer;
use metis_mesh_core::records::{
    decode_battery, encode_battery, encode_stored_contact, encode_stored_message, StoredContact,
    StoredMessage,
};
use crate::sd::SdService;
use metis_mesh_core::store::{
    frame_record, parse_segment, scan_records, segment_header, BlobStore, SegmentedLog,
    StoreError, FRAME_HEADER, SEG_HEADER,
};

pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(2 * 60);
pub const MIN_EVENT_SAMPLE_INTERVAL: Duration = Duration::from_secs(15);

const SEGMENT_A: &str = "DATA/BATTA.LOG";
const SEGMENT_B: &str = "DATA/BATTB.LOG";
const SEGMENT_BYTES: usize = 32 * 1024;

/// Graph size used by the Battery Stats overlay (matches the simulator).
pub const GRAPH_W: f32 = 244.0;
pub const GRAPH_H: f32 = 72.0;

/// Everything the Battery Stats overlay shows, derived from the stored history.
pub struct HistorySummary {
    pub stats: BatteryStats,
    pub graph: alloc::string::String,
}

/// Reads all valid samples from `store` (internal flash or the card), oldest first.
/// Undecodable records are skipped.
pub fn load_from<S: BlobStore>(store: &mut S) -> Result<Vec<BatterySample>, StoreError> {
    let mut log = SegmentedLog::new(store, SEGMENT_A, SEGMENT_B, SEGMENT_BYTES);
    log.open()?;
    Ok(log
        .records()
        .iter()
        .filter_map(|r| decode_battery(r).ok())
        .collect())
}

/// Appends one sample to `store`. Returns how many bytes of torn tail were discarded on open.
pub fn record_to<S: BlobStore>(store: &mut S, sample: BatterySample) -> Result<usize, StoreError> {
    let mut log = SegmentedLog::new(store, SEGMENT_A, SEGMENT_B, SEGMENT_BYTES);
    let report = log.open()?;
    log.append(&encode_battery(&sample))?;
    Ok(report.discarded_bytes)
}

/// Builds the overlay summary from loaded samples.
pub fn summarize(samples: &[BatterySample]) -> HistorySummary {
    HistorySummary {
        stats: compute_stats(samples),
        graph: graph_path(samples, GRAPH_W, GRAPH_H),
    }
}

// ---------------------------------------------------------------------------------------------
// Optional microSD archive mirroring for chat messages & contacts (when `save_to_sd` is enabled)
// ---------------------------------------------------------------------------------------------

const MSG_SEG_A: &str = "DATA/MSGSA.LOG";
const MSG_SEG_B: &str = "DATA/MSGSB.LOG";
const MSG_SEG_BYTES: usize = 256 * 1024;

const CONTACT_SEG_A: &str = "DATA/CNTCA.LOG";
const CONTACT_SEG_B: &str = "DATA/CNTCB.LOG";
const CONTACT_SEG_BYTES: usize = 128 * 1024;

/// Lightweight cursor for a two-file `SegmentedLog` on microSD.
///
/// Unlike `SegmentedLog`, this does not hold a borrow of `SdService` or keep all historical
/// records in RAM. It scans the two segment files once on SD mount, then appends each new
/// framed record in a single `append_file` call (~1 ms) to avoid SPI2 bus contention.
pub struct SdAppendCursor {
    names: [&'static str; 2],
    max_segment_bytes: usize,
    active: Option<(usize, u32, usize)>,
    dirty: bool,
    ready: bool,
}

impl SdAppendCursor {
    pub const fn messages() -> Self {
        Self {
            names: [MSG_SEG_A, MSG_SEG_B],
            max_segment_bytes: MSG_SEG_BYTES,
            active: None,
            dirty: false,
            ready: false,
        }
    }

    pub const fn contacts() -> Self {
        Self {
            names: [CONTACT_SEG_A, CONTACT_SEG_B],
            max_segment_bytes: CONTACT_SEG_BYTES,
            active: None,
            dirty: false,
            ready: false,
        }
    }

    /// Resets cursor state when the microSD card is removed.
    pub fn reset(&mut self) {
        self.active = None;
        self.dirty = false;
        self.ready = false;
    }

    /// Inspects both segment files on a newly mounted card so future appends continue cleanly
    /// (or rotate immediately if the newest segment ended with a torn tail).
    pub fn sync_mount(&mut self, sd: &mut SdService<'_, '_>) -> Result<usize, StoreError> {
        self.reset();
        let mut best: Option<(usize, u32, usize, bool)> = None;
        let mut total_records = 0usize;
        for idx in 0..2usize {
            let Some(bytes) = sd.read(self.names[idx])? else {
                continue;
            };
            let Some((gen, body)) = parse_segment(&bytes) else {
                continue;
            };
            let scan = scan_records(body);
            total_records += scan.records.len();
            let valid_len = SEG_HEADER + (body.len() - scan.discarded_bytes);
            let torn = scan.discarded_bytes > 0;
            let newer = best.map_or(true, |(_, g, _, _)| seq_is_newer(gen, g));
            if newer {
                best = Some((idx, gen, valid_len, torn));
            }
        }
        match best {
            Some((idx, gen, len, false)) => {
                self.active = Some((idx, gen, len));
                self.dirty = false;
            }
            Some((idx, gen, len, true)) => {
                self.active = Some((idx, gen, len));
                self.dirty = true;
            }
            None => {
                self.active = None;
                self.dirty = false;
            }
        }
        self.ready = true;
        Ok(total_records)
    }

    fn append_payload(
        &mut self,
        sd: &mut SdService<'_, '_>,
        payload: &[u8],
    ) -> Result<(), StoreError> {
        if !self.ready {
            let _ = self.sync_mount(sd)?;
        }
        let mut frame = Vec::with_capacity(FRAME_HEADER + payload.len());
        frame_record(payload, &mut frame);

        let needs_rotate = match self.active {
            None => true,
            Some((_, _, len)) => self.dirty || len + frame.len() > self.max_segment_bytes,
        };
        if needs_rotate {
            let (next_idx, next_gen) = match self.active {
                Some((idx, gen, _)) => (1 - idx, gen.wrapping_add(1)),
                None => (0, 1),
            };
            sd.write(self.names[next_idx], &segment_header(next_gen))?;
            self.active = Some((next_idx, next_gen, SEG_HEADER));
            self.dirty = false;
        }

        let (idx, _, _) = self.active.ok_or(StoreError::Io)?;
        if let Err(e) = sd.append(self.names[idx], &frame) {
            self.dirty = true;
            return Err(e);
        }
        if let Some((_, _, len)) = self.active.as_mut() {
            *len += frame.len();
        }
        Ok(())
    }

    pub fn append_message(
        &mut self,
        sd: &mut SdService<'_, '_>,
        msg: &StoredMessage,
    ) -> Result<(), StoreError> {
        self.append_payload(sd, &encode_stored_message(msg))
    }

    pub fn append_contact(
        &mut self,
        sd: &mut SdService<'_, '_>,
        contact: &StoredContact,
    ) -> Result<(), StoreError> {
        self.append_payload(sd, &encode_stored_contact(contact))
    }
}
