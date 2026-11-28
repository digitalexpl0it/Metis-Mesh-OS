//! Power-safe single-record key store for internal flash (the `kv` partition).
//!
//! Two sectors form a ping-pong pair. Each save erases the *inactive* sector and writes a
//! new record with a higher sequence number. A power cut during the write leaves the other
//! sector untouched, so the previous value always survives. On load, the valid record with
//! the highest sequence number wins.
//!
//! Record layout (padded with `0xFF` to the flash write granularity of 4 bytes):
//!
//! ```text
//! magic "MMKV" | seq u32 LE | len u32 LE | payload[len] | crc32 LE (over magic..payload)
//! ```
//!
//! The store is generic over [`FlashIo`] so it can be exercised on the host with an
//! in-memory flash that injects failures.

use alloc::vec;
use alloc::vec::Vec;

use crate::crc::crc32;

pub const SECTOR_SIZE: u32 = 4096;
/// Flash write granularity. Records are padded to a multiple of this.
pub const WRITE_ALIGN: usize = 4;
const MAGIC: [u8; 4] = *b"MMKV";
const HEADER: usize = 4 + 4 + 4;
const TRAILER: usize = 4;
/// Largest payload a single slot can hold.
pub const MAX_PAYLOAD: usize = SECTOR_SIZE as usize - HEADER - TRAILER;

/// Minimal raw-flash interface. Offsets are absolute byte offsets into the flash chip.
pub trait FlashIo {
    type Error: core::fmt::Debug;

    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error>;
    /// Erases the 4 KiB sector that starts at `offset` (sector-aligned).
    fn erase_sector(&mut self, offset: u32) -> Result<(), Self::Error>;
    /// Writes `data` at `offset`. Both are multiples of [`WRITE_ALIGN`].
    fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum KvError<E> {
    Flash(E),
    TooLarge { len: usize, max: usize },
}

/// A ping-pong pair of sectors starting at `base`.
#[derive(Clone, Copy, Debug)]
pub struct DualSlot {
    base: u32,
}

#[derive(Debug, PartialEq, Eq)]
struct Found {
    seq: u32,
    /// 0 or 1: which sector holds this record.
    slot: u8,
    payload: Vec<u8>,
}

impl DualSlot {
    /// `base` must be sector-aligned. The pair occupies `base .. base + 2 * SECTOR_SIZE`.
    pub const fn new(base: u32) -> Self {
        Self { base }
    }

    fn sector(&self, slot: u8) -> u32 {
        self.base + u32::from(slot) * SECTOR_SIZE
    }

    /// Returns the newest intact payload, or `None` if neither sector holds a valid record.
    pub fn load<F: FlashIo>(&self, flash: &mut F) -> Result<Option<Vec<u8>>, KvError<F::Error>> {
        Ok(self.newest(flash)?.map(|f| f.payload))
    }

    /// Stores `payload` durably. Returns the sequence number written.
    pub fn save<F: FlashIo>(&self, flash: &mut F, payload: &[u8]) -> Result<u32, KvError<F::Error>> {
        if payload.len() > MAX_PAYLOAD {
            return Err(KvError::TooLarge {
                len: payload.len(),
                max: MAX_PAYLOAD,
            });
        }
        let (seq, target) = match self.newest(flash)? {
            // Write into the sector that does not hold the newest record.
            Some(found) => (found.seq.wrapping_add(1), 1 - found.slot),
            None => (1, 0),
        };
        let record = encode_record(seq, payload);
        flash.erase_sector(self.sector(target)).map_err(KvError::Flash)?;
        flash.write(self.sector(target), &record).map_err(KvError::Flash)?;
        Ok(seq)
    }

    fn newest<F: FlashIo>(&self, flash: &mut F) -> Result<Option<Found>, KvError<F::Error>> {
        let mut best: Option<Found> = None;
        for slot in 0..2u8 {
            let mut sector = vec![0u8; SECTOR_SIZE as usize];
            flash
                .read(self.sector(slot), &mut sector)
                .map_err(KvError::Flash)?;
            if let Some((seq, payload)) = decode_record(&sector) {
                let newer = best.as_ref().map_or(true, |b| seq_is_newer(seq, b.seq));
                if newer {
                    best = Some(Found { seq, slot, payload });
                }
            }
        }
        Ok(best)
    }
}

/// Sequence comparison that tolerates `u32` wrap-around (serial-number arithmetic).
pub(crate) fn seq_is_newer(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) != 0 && a.wrapping_sub(b) < 0x8000_0000
}

fn encode_record(seq: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + payload.len() + TRAILER + WRITE_ALIGN);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    let crc = crc32(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    while out.len() % WRITE_ALIGN != 0 {
        out.push(0xFF);
    }
    out
}

/// Returns `(seq, payload)` if `sector` starts with a record whose CRC matches.
fn decode_record(sector: &[u8]) -> Option<(u32, Vec<u8>)> {
    if sector.len() < HEADER + TRAILER || sector[..4] != MAGIC {
        return None;
    }
    let seq = u32::from_le_bytes([sector[4], sector[5], sector[6], sector[7]]);
    let len = u32::from_le_bytes([sector[8], sector[9], sector[10], sector[11]]) as usize;
    if len > MAX_PAYLOAD {
        return None;
    }
    let body_end = HEADER + len;
    let crc_stored = u32::from_le_bytes([
        sector[body_end],
        sector[body_end + 1],
        sector[body_end + 2],
        sector[body_end + 3],
    ]);
    if crc32(&sector[..body_end]) != crc_stored {
        return None;
    }
    Some((seq, sector[HEADER..body_end].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    /// RAM flash with NOR semantics: writes can only clear bits, erase sets them to 0xFF.
    /// `fail_after` makes the Nth future write fail after writing only half its bytes,
    /// which is what a power cut looks like.
    struct RamFlash {
        mem: Vec<u8>,
        writes_left: Option<usize>,
    }

    impl RamFlash {
        fn new(sectors: usize) -> Self {
            Self {
                mem: vec![0xFF; sectors * SECTOR_SIZE as usize],
                writes_left: None,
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
            if let Some(left) = self.writes_left.as_mut() {
                if *left == 0 {
                    self.writes_left = None;
                    // Half the bytes land, then power drops.
                    let half = data.len() / 2;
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

    #[test]
    fn empty_flash_loads_none() {
        let mut flash = RamFlash::new(2);
        assert_eq!(DualSlot::new(0).load(&mut flash).unwrap(), None);
    }

    #[test]
    fn save_then_load_returns_latest_value() {
        let mut flash = RamFlash::new(2);
        let kv = DualSlot::new(0);
        assert_eq!(kv.save(&mut flash, b"first").unwrap(), 1);
        assert_eq!(kv.save(&mut flash, b"second").unwrap(), 2);
        assert_eq!(kv.save(&mut flash, b"third").unwrap(), 3);
        assert_eq!(kv.load(&mut flash).unwrap(), Some(b"third".to_vec()));
    }

    #[test]
    fn power_cut_during_save_keeps_previous_value() {
        let mut flash = RamFlash::new(2);
        let kv = DualSlot::new(0);
        kv.save(&mut flash, b"stable").unwrap();
        flash.writes_left = Some(0);
        assert_eq!(kv.save(&mut flash, b"torn-update"), Err(KvError::Flash(PowerCut)));
        assert_eq!(kv.load(&mut flash).unwrap(), Some(b"stable".to_vec()));
    }

    #[test]
    fn corrupt_newest_record_falls_back_to_older_one() {
        let mut flash = RamFlash::new(2);
        let kv = DualSlot::new(0);
        kv.save(&mut flash, b"old").unwrap(); // sector 0
        kv.save(&mut flash, b"new").unwrap(); // sector 1
        flash.mem[SECTOR_SIZE as usize + HEADER] ^= 0x01; // flip a payload bit
        assert_eq!(kv.load(&mut flash).unwrap(), Some(b"old".to_vec()));
    }

    #[test]
    fn oversized_payload_is_rejected_without_touching_flash() {
        let mut flash = RamFlash::new(2);
        let kv = DualSlot::new(0);
        kv.save(&mut flash, b"keep").unwrap();
        let big = vec![7u8; MAX_PAYLOAD + 1];
        assert_eq!(
            kv.save(&mut flash, &big),
            Err(KvError::TooLarge {
                len: MAX_PAYLOAD + 1,
                max: MAX_PAYLOAD
            })
        );
        assert_eq!(kv.load(&mut flash).unwrap(), Some(b"keep".to_vec()));
    }

    #[test]
    fn sequence_comparison_handles_wraparound() {
        assert!(seq_is_newer(2, 1));
        assert!(!seq_is_newer(1, 2));
        assert!(seq_is_newer(0, u32::MAX));
        assert!(!seq_is_newer(5, 5));
    }
}
