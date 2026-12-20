//! Internal LittleFS volume on the free `storage` region, as used by the Files app's `/flash`.
//!
//! The volume logic (mount per operation, formatting policy, file operations, and host tests)
//! lives in `metis_mesh_core::lfs_volume`. This module only adapts `esp-storage` to LittleFS
//! block geometry and supplies the C library shims that the LittleFS core needs on bare metal.
//! The volume lives at [`FS_OFFSET`](crate::storage::FS_OFFSET) (`FS_SECTORS` x 4 KiB).

use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};
use esp_storage::FlashStorage;
use littlefs2::driver::Storage;
use littlefs2::io::Error as LfsError;

use crate::storage::{FS_OFFSET, FS_SECTORS};

pub use metis_mesh_core::lfs_volume::{FsError, InitOutcome};

/// The internal volume as the firmware uses it.
pub type FlashFs = metis_mesh_core::lfs_volume::LfsVolume<FlashBlockDevice>;

/// Opens the internal volume handle. Nothing touches flash until [`FlashFs::init`] runs.
pub fn open_flash_fs() -> FlashFs {
    FlashFs::new(FlashBlockDevice::new())
}

/// Adapts `esp-storage` to LittleFS block geometry (4-byte reads and writes, 4 KiB blocks).
pub struct FlashBlockDevice {
    flash: FlashStorage,
}

impl FlashBlockDevice {
    pub fn new() -> Self {
        Self {
            flash: FlashStorage::new(),
        }
    }

    fn abs(off: usize) -> u32 {
        FS_OFFSET + off as u32
    }
}

impl Storage for FlashBlockDevice {
    const READ_SIZE: usize = 4;
    const WRITE_SIZE: usize = 4;
    const BLOCK_SIZE: usize = 4096;
    const BLOCK_COUNT: usize = FS_SECTORS as usize;
    /// Wear-leveling window. LittleFS rotates blocks roughly every this many erases.
    const BLOCK_CYCLES: isize = 500;

    type CACHE_SIZE = typenum::U512;
    type LOOKAHEAD_SIZE = typenum::U16;

    fn read(&mut self, off: usize, buf: &mut [u8]) -> Result<usize, LfsError> {
        ReadNorFlash::read(&mut self.flash, Self::abs(off), buf).map_err(|_| LfsError::IO)?;
        Ok(buf.len())
    }

    fn write(&mut self, off: usize, data: &[u8]) -> Result<usize, LfsError> {
        NorFlash::write(&mut self.flash, Self::abs(off), data).map_err(|_| LfsError::IO)?;
        Ok(data.len())
    }

    fn erase(&mut self, off: usize, len: usize) -> Result<usize, LfsError> {
        // Large pack installs erase hundreds of blocks inside one render-loop pass.
        crate::crash::feed_watchdog();
        let from = Self::abs(off);
        NorFlash::erase(&mut self.flash, from, from + len as u32).map_err(|_| LfsError::IO)?;
        Ok(len)
    }
}

// ---------------------------------------------------------------------------------------------
// C library shims for the LittleFS core. The ESP32-S3 ROM provides memcpy/memset/strchr but not
// `strspn`/`strcspn`, and the bare-metal link has no libc. Both are tiny, so they live here.
// ---------------------------------------------------------------------------------------------

/// Returns `true` when `c` appears in the NUL-terminated set `set`.
///
/// # Safety
/// `set` must point to a valid NUL-terminated byte string.
unsafe fn byte_in_set(c: u8, set: *const u8) -> bool {
    let mut p = set;
    loop {
        let b = *p;
        if b == 0 {
            return false;
        }
        if b == c {
            return true;
        }
        p = p.add(1);
    }
}

/// Length of the leading run of `s` made only of bytes in `accept`.
///
/// # Safety
/// Both pointers must be valid NUL-terminated byte strings.
#[no_mangle]
pub unsafe extern "C" fn strspn(s: *const u8, accept: *const u8) -> usize {
    let mut n = 0usize;
    loop {
        let c = *s.add(n);
        if c == 0 || !byte_in_set(c, accept) {
            return n;
        }
        n += 1;
    }
}

/// Length of the leading run of `s` made of bytes not in `reject`.
///
/// # Safety
/// Both pointers must be valid NUL-terminated byte strings.
#[no_mangle]
pub unsafe extern "C" fn strcspn(s: *const u8, reject: *const u8) -> usize {
    let mut n = 0usize;
    loop {
        let c = *s.add(n);
        if c == 0 || byte_in_set(c, reject) {
            return n;
        }
        n += 1;
    }
}
