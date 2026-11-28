//! Battery history on the microSD card (`DATA/BATTA.LOG`, `DATA/BATTB.LOG`).
//!
//! One sample is appended every [`SAMPLE_INTERVAL`] while a card is mounted. The log is a
//! [`SegmentedLog`], so each record is CRC-checked and a power cut mid-write costs at most
//! that one sample. Old history is recycled automatically once both segments fill.
//!
//! The log is reopened on each append rather than kept across loop iterations. It is small
//! (two 32 KiB segments), so a reopen costs a few tens of milliseconds every 10 minutes and
//! avoids holding a borrow of the SD service for the lifetime of the app.

use alloc::vec::Vec;

use embassy_time::Duration;
use metis_mesh_core::battery::{compute_stats, graph_path, BatterySample, BatteryStats};
use metis_mesh_core::records::{decode_battery, encode_battery};
use metis_mesh_core::store::{SegmentedLog, StoreError};

use crate::sd::SdService;

pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(10 * 60);

const SEGMENT_A: &str = "DATA/BATTA.LOG";
const SEGMENT_B: &str = "DATA/BATTB.LOG";
const SEGMENT_BYTES: usize = 32 * 1024;

/// Graph size used by the Battery Stats overlay (matches the simulator).
pub const GRAPH_W: f32 = 244.0;
pub const GRAPH_H: f32 = 72.0;

/// Everything the Battery Stats overlay shows, derived from the stored history.
pub struct HistorySummary {
    pub samples: usize,
    pub stats: BatteryStats,
    pub graph: alloc::string::String,
}

/// Reads all valid samples from the card, oldest first. Undecodable records are skipped.
pub fn load(sd: &mut SdService<'_, '_>) -> Result<Vec<BatterySample>, StoreError> {
    let mut log = SegmentedLog::new(sd, SEGMENT_A, SEGMENT_B, SEGMENT_BYTES);
    log.open()?;
    Ok(log
        .records()
        .iter()
        .filter_map(|r| decode_battery(r).ok())
        .collect())
}

/// Appends one sample. Returns how many bytes of torn tail were discarded on open.
pub fn record(sd: &mut SdService<'_, '_>, sample: BatterySample) -> Result<usize, StoreError> {
    let mut log = SegmentedLog::new(sd, SEGMENT_A, SEGMENT_B, SEGMENT_BYTES);
    let report = log.open()?;
    log.append(&encode_battery(&sample))?;
    Ok(report.discarded_bytes)
}

/// Builds the overlay summary from loaded samples.
pub fn summarize(samples: &[BatterySample]) -> HistorySummary {
    HistorySummary {
        samples: samples.len(),
        stats: compute_stats(samples),
        graph: graph_path(samples, GRAPH_W, GRAPH_H),
    }
}
