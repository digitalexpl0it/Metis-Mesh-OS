//! Ephemeral RX packet ring for Market `PKT_*` syscalls (API v2.2).
//!
//! Not persisted — session RAM only. Newest-first when snapshotted for the VM.

use alloc::string::String;

/// Capacity matches `MAX_LIST_ROWS` so one `EMIT_LIST` can show the full ring.
pub const PKT_LOG_CAP: usize = 32;

/// `PKT_I32_AT` field 0 — coarse payload class.
pub const PKT_KIND_OTHER: i32 = 0;
pub const PKT_KIND_ADVERT: i32 = 1;
pub const PKT_KIND_TEXT: i32 = 2;

#[derive(Clone, Debug, Default)]
pub struct PktLogEntry {
    pub kind: i32,
    pub rssi_dbm: i32,
    pub snr_x10: i32,
    pub hops: i32,
    pub unix_secs: i32,
    /// MeshCore `PayloadType as u8` (`PKT_I32_AT` field 6).
    pub payload_type: u8,
    /// `0` Flood (incl. transport-flood), `1` Direct (incl. transport-direct) — `PKT_I32_AT` field 7.
    pub route: u8,
    pub name: String,
    pub pubkey8: String,
    pub detail: String,
}

/// Fixed ring; `push` overwrites the oldest once full.
#[derive(Debug)]
pub struct PktLogRing {
    buf: [PktLogEntry; PKT_LOG_CAP],
    /// Absolute write counter (wraps).
    head: u32,
    len: u8,
}

impl Default for PktLogRing {
    fn default() -> Self {
        Self {
            buf: core::array::from_fn(|_| PktLogEntry::default()),
            head: 0,
            len: 0,
        }
    }
}

impl PktLogRing {
    #[allow(dead_code)]
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    pub fn push(&mut self, entry: PktLogEntry) {
        let i = (self.head as usize) % PKT_LOG_CAP;
        self.buf[i] = entry;
        self.head = self.head.wrapping_add(1);
        if usize::from(self.len) < PKT_LOG_CAP {
            self.len = self.len.saturating_add(1);
        }
    }

    /// Newest-first: index `0` is the most recent push.
    pub fn get_newest(&self, index: usize) -> Option<&PktLogEntry> {
        if index >= usize::from(self.len) {
            return None;
        }
        let newest = self.head.wrapping_sub(1);
        let slot = newest.wrapping_sub(index as u32) as usize % PKT_LOG_CAP;
        Some(&self.buf[slot])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_first_and_cap() {
        let mut r = PktLogRing::default();
        for i in 0..40 {
            r.push(PktLogEntry {
                kind: 0,
                rssi_dbm: i,
                snr_x10: 0,
                hops: 0,
                unix_secs: i,
                payload_type: 0,
                route: 0,
                name: String::new(),
                pubkey8: String::new(),
                detail: String::new(),
            });
        }
        assert_eq!(r.len(), PKT_LOG_CAP);
        assert_eq!(r.get_newest(0).unwrap().rssi_dbm, 39);
        assert_eq!(r.get_newest(31).unwrap().rssi_dbm, 8);
        assert!(r.get_newest(32).is_none());
    }
}
