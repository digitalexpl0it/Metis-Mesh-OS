//! Power-cut-safe, CRC32-checked multi-sector blob store for internal NOR flash.
//!
//! Designed for read-mostly bulk assets stored in the internal `storage` partition
//! (such as `emoji.pack`, alert sound packs, or offline tile indexes) and loaded into
//! PSRAM at boot so the device works without an SD card.
//!
//! Layout inside `[base_offset .. base_offset + sectors * SECTOR_SIZE)`:
//!
//! ```text
//! offset 0..16  : Header (written LAST for power-cut safety)
//!                   magic "MMBL" (4 B) | version u8 (1) | reserved [0; 3]
//!                   payload_len u32 LE | payload_crc32 u32 LE
//! offset 16..   : Raw payload bytes (4-byte aligned write, padded with 0xFF)
//! ```
//!
//! Write sequence:
//! 1. Erase sector 0 first (immediately invalidates any previous header).
//! 2. Erase the remaining sectors needed for `HEADER_LEN + payload.len()`.
//! 3. Write all payload bytes starting at `base_offset + HEADER_LEN`.
//! 4. Write the 16-byte header at `base_offset` last.
//!
//! If power is lost at any point before step 4 completes, the header is all `0xFF`
//! (or CRC-mismatched) and `load()` cleanly returns `Ok(None)`.

use alloc::vec;
use alloc::vec::Vec;

use crate::crc::crc32;
use crate::flash_kv::{FlashIo, SECTOR_SIZE, WRITE_ALIGN};

const MAGIC: [u8; 4] = *b"MMBL";
const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobInfo {
    pub len: u32,
    pub crc32: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum BlobError<E> {
    Flash(E),
    Empty,
    TooLarge { len: usize, max: usize },
}

/// A fixed-region multi-sector blob slot in internal NOR flash.
#[derive(Debug, Clone, Copy)]
pub struct FlashBlob {
    base_offset: u32,
    sectors: u32,
}

impl FlashBlob {
    pub const fn new(base_offset: u32, sectors: u32) -> Self {
        Self {
            base_offset,
            sectors,
        }
    }

    pub const fn byte_capacity(&self) -> usize {
        (self.sectors as usize) * (SECTOR_SIZE as usize)
    }

    pub const fn max_payload(&self) -> usize {
        self.byte_capacity().saturating_sub(HEADER_LEN)
    }

    /// Reads only the 16-byte header to check whether a valid-looking blob is present
    /// (without reading or verifying the full payload). Useful for UI size reporting and
    /// quick SD-vs-flash change detection.
    pub fn peek_info<F: FlashIo>(&self, io: &mut F) -> Result<Option<BlobInfo>, BlobError<F::Error>> {
        let mut hdr = [0u8; HEADER_LEN];
        io.read(self.base_offset, &mut hdr).map_err(BlobError::Flash)?;
        Ok(self.parse_header(&hdr))
    }

    /// Loads and CRC32-verifies the stored blob. Returns `Ok(None)` if empty, torn, or corrupt.
    pub fn load<F: FlashIo>(&self, io: &mut F) -> Result<Option<Vec<u8>>, BlobError<F::Error>> {
        let Some(info) = self.peek_info(io)? else {
            return Ok(None);
        };
        let len = info.len as usize;
        // `esp-storage` requires 4-byte aligned read lengths as well as offsets.
        // Because `byte_capacity()` is sector-aligned (4 KiB), rounding `len` up
        // to `WRITE_ALIGN` always stays inside the allocated blob region.
        let padded_len = (len + WRITE_ALIGN - 1) & !(WRITE_ALIGN - 1);
        let mut buf = vec![0u8; padded_len];
        // Read in 4 KiB chunks so stack/bus transfers stay bounded.
        let mut read_off = 0usize;
        while read_off < padded_len {
            let chunk = (padded_len - read_off).min(SECTOR_SIZE as usize);
            io.read(
                self.base_offset + HEADER_LEN as u32 + read_off as u32,
                &mut buf[read_off..read_off + chunk],
            )
            .map_err(BlobError::Flash)?;
            read_off += chunk;
        }
        buf.truncate(len);
        if crc32(&buf) != info.crc32 {
            return Ok(None);
        }
        Ok(Some(buf))
    }

    /// Erases the required sectors, writes `payload`, and commits the 16-byte header last.
    pub fn save<F: FlashIo>(&self, io: &mut F, payload: &[u8]) -> Result<BlobInfo, BlobError<F::Error>> {
        if payload.is_empty() {
            return Err(BlobError::Empty);
        }
        if payload.len() > self.max_payload() {
            return Err(BlobError::TooLarge {
                len: payload.len(),
                max: self.max_payload(),
            });
        }

        let total_bytes = HEADER_LEN + payload.len();
        let needed_sectors = ((total_bytes + SECTOR_SIZE as usize - 1) / SECTOR_SIZE as usize) as u32;

        // 1. Erase sector 0 first to invalidate any prior header, then remaining sectors.
        for s in 0..needed_sectors {
            io.erase_sector(self.base_offset + s * SECTOR_SIZE)
                .map_err(BlobError::Flash)?;
        }

        // 2. Write payload in 4-byte-aligned chunks (256-byte staging buffer on stack).
        let mut written = 0usize;
        let mut stage = [0xFFu8; 256];
        while written < payload.len() {
            let take = (payload.len() - written).min(stage.len());
            let aligned = (take + WRITE_ALIGN - 1) & !(WRITE_ALIGN - 1);
            stage[..take].copy_from_slice(&payload[written..written + take]);
            for b in &mut stage[take..aligned] {
                *b = 0xFF;
            }
            io.write(
                self.base_offset + HEADER_LEN as u32 + written as u32,
                &stage[..aligned],
            )
            .map_err(BlobError::Flash)?;
            written += take;
        }

        // 3. Commit header last.
        let crc = crc32(payload);
        let mut hdr = [0u8; HEADER_LEN];
        hdr[0..4].copy_from_slice(&MAGIC);
        hdr[4] = VERSION;
        hdr[8..12].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        hdr[12..16].copy_from_slice(&crc.to_le_bytes());
        io.write(self.base_offset, &hdr).map_err(BlobError::Flash)?;

        Ok(BlobInfo {
            len: payload.len() as u32,
            crc32: crc,
        })
    }

    /// Invalidates the blob by erasing sector 0.
    pub fn clear<F: FlashIo>(&self, io: &mut F) -> Result<(), BlobError<F::Error>> {
        io.erase_sector(self.base_offset).map_err(BlobError::Flash)
    }

    fn parse_header(&self, hdr: &[u8; HEADER_LEN]) -> Option<BlobInfo> {
        if hdr[0..4] != MAGIC || hdr[4] != VERSION {
            return None;
        }
        let len = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
        if len == 0 || (len as usize) > self.max_payload() {
            return None;
        }
        let crc = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
        Some(BlobInfo { len, crc32: crc })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    struct MemFlash {
        data: Vec<u8>,
        fail_after_writes: Option<usize>,
        writes: usize,
    }

    impl MemFlash {
        fn new(sectors: u32) -> Self {
            Self {
                data: vec![0xFFu8; (sectors * SECTOR_SIZE) as usize],
                fail_after_writes: None,
                writes: 0,
            }
        }
    }

    impl FlashIo for MemFlash {
        type Error = &'static str;

        fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
            assert_eq!(offset as usize % WRITE_ALIGN, 0);
            assert_eq!(buf.len() % WRITE_ALIGN, 0);
            let start = offset as usize;
            buf.copy_from_slice(&self.data[start..start + buf.len()]);
            Ok(())
        }

        fn erase_sector(&mut self, offset: u32) -> Result<(), Self::Error> {
            assert_eq!(offset % SECTOR_SIZE, 0);
            let start = offset as usize;
            for b in &mut self.data[start..start + SECTOR_SIZE as usize] {
                *b = 0xFF;
            }
            Ok(())
        }

        fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error> {
            assert_eq!(offset as usize % WRITE_ALIGN, 0);
            assert_eq!(data.len() % WRITE_ALIGN, 0);
            if let Some(limit) = self.fail_after_writes {
                if self.writes >= limit {
                    return Err("power cut");
                }
            }
            self.writes += 1;
            let start = offset as usize;
            for (dst, &src) in self.data[start..start + data.len()].iter_mut().zip(data) {
                *dst &= src;
            }
            Ok(())
        }
    }

    #[test]
    fn save_peek_and_load_multi_sector_unaligned_length() {
        let mut flash = MemFlash::new(4);
        let slot = FlashBlob::new(0, 4);
        assert_eq!(slot.load(&mut flash).unwrap(), None);

        // 5003 bytes spans 2 sectors and is not 4-byte aligned.
        let payload: Vec<u8> = (0..5003u32).map(|i| (i.wrapping_mul(37) & 0xFF) as u8).collect();
        let info = slot.save(&mut flash, &payload).unwrap();
        assert_eq!(info.len, 5003);
        assert_eq!(slot.peek_info(&mut flash).unwrap(), Some(info));
        assert_eq!(slot.load(&mut flash).unwrap().as_deref(), Some(payload.as_slice()));
    }

    #[test]
    fn corrupt_payload_byte_is_rejected_by_crc() {
        let mut flash = MemFlash::new(2);
        let slot = FlashBlob::new(0, 2);
        let payload = b"hello metis emoji pack".to_vec();
        slot.save(&mut flash, &payload).unwrap();

        // Flip a bit in the payload.
        flash.data[HEADER_LEN + 5] ^= 0x01;
        assert_eq!(slot.load(&mut flash).unwrap(), None);
    }

    #[test]
    fn power_cut_mid_write_leaves_blob_absent_not_corrupt() {
        let mut flash = MemFlash::new(3);
        let slot = FlashBlob::new(0, 3);
        let payload = vec![0x5Au8; 600];
        // Allow 2 payload writes, fail before the final header commit.
        flash.fail_after_writes = Some(2);
        assert_eq!(slot.save(&mut flash, &payload), Err(BlobError::Flash("power cut")));
        assert_eq!(slot.peek_info(&mut flash).unwrap(), None);
        assert_eq!(slot.load(&mut flash).unwrap(), None);
    }

    #[test]
    fn rejects_empty_and_oversized_payloads() {
        let mut flash = MemFlash::new(2);
        let slot = FlashBlob::new(0, 2);
        assert_eq!(slot.save(&mut flash, &[]), Err(BlobError::Empty));
        let too_big = vec![0u8; slot.max_payload() + 1];
        assert!(matches!(
            slot.save(&mut flash, &too_big),
            Err(BlobError::TooLarge { .. })
        ));
    }
}
