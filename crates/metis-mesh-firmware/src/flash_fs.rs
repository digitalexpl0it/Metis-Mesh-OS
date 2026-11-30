//! Browsable internal filesystem: a LittleFS volume over the free `storage` region.
//!
//! The volume lives at [`FS_OFFSET`](crate::storage::FS_OFFSET) (`FS_SECTORS` x 4 KiB) and is
//! the internal-flash counterpart of the microSD card. Battery history, encrypted backups, and
//! anything else a user can browse live here, so the device works with no SD card inserted.
//!
//! LittleFS is power-cut safe and wear-levels the region itself. The volume is mounted per
//! operation rather than held open, so no filesystem state survives across the render loop and
//! a failed operation cannot leave a half-open handle behind.

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};
use esp_storage::FlashStorage;
use littlefs2::driver::Storage;
use littlefs2::fs::{Allocation, File, Filesystem};
use littlefs2::io::Error as LfsError;
use littlefs2::path::PathBuf;

use metis_mesh_core::store::{BlobStore, StoreError};

use crate::storage::{FS_OFFSET, FS_SECTORS};

/// Directories created on a freshly formatted volume, mirroring the microSD layout.
const DEFAULT_DIRS: [&str; 2] = ["DATA", "BACKUPS"];

/// Errors surfaced to the Files app and the battery/backup writers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    /// The region could not be formatted or mounted.
    Mount,
    NotFound,
    AlreadyExists,
    NoSpace,
    Corrupt,
    /// Underlying NOR flash read, write, or erase failed.
    Io,
    /// Path was empty, too long, or not valid for LittleFS.
    Invalid,
}

/// One entry from [`FlashFs::list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u32,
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
        let from = Self::abs(off);
        NorFlash::erase(&mut self.flash, from, from + len as u32).map_err(|_| LfsError::IO)?;
        Ok(len)
    }
}

/// Handle to the internal LittleFS volume. Cheap to keep in the main loop: it owns only the
/// block device and a heap-allocated LittleFS working buffer.
pub struct FlashFs {
    device: FlashBlockDevice,
    alloc: Box<Allocation<FlashBlockDevice>>,
}

impl FlashFs {
    pub fn new() -> Self {
        Self {
            device: FlashBlockDevice::new(),
            alloc: Box::new(Filesystem::<FlashBlockDevice>::allocate()),
        }
    }

    /// Mounts the volume, formatting it first when the region is blank or damaged.
    /// Returns `true` when a format happened, so the caller can say so in a toast.
    pub fn init(&mut self) -> Result<bool, FsError> {
        let mut formatted = false;
        if !Filesystem::is_mountable(&mut self.device) {
            Filesystem::format(&mut self.device).map_err(|_| FsError::Mount)?;
            formatted = true;
        }
        self.with_fs(|fs| {
            for dir in DEFAULT_DIRS {
                let path = PathBuf::try_from(alloc::format!("/{dir}").as_str())
                    .map_err(|_| LfsError::INVALID)?;
                match fs.create_dir(&path) {
                    Ok(()) => {}
                    Err(e) if e == LfsError::ENTRY_ALREADY_EXISTED => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        })
        .map_err(map_lfs)?;
        Ok(formatted)
    }

    /// Lists the entries of `dir` (for example `"/"` or `"/DATA"`), directories first, then by
    /// name. `.` and `..` are skipped.
    pub fn list(&mut self, dir: &str) -> Result<Vec<FsEntry>, FsError> {
        let path = to_path(dir)?;
        let mut out = self.with_fs(|fs| {
            let mut entries = Vec::new();
            fs.read_dir_and_then(&path, |iter| {
                for entry in iter {
                    let entry = entry?;
                    let name = entry.file_name().as_ref().to_string();
                    if name == "." || name == ".." {
                        continue;
                    }
                    let meta = entry.metadata();
                    entries.push(FsEntry {
                        name,
                        is_dir: meta.is_dir(),
                        size: meta.len() as u32,
                    });
                }
                Ok(())
            })?;
            Ok(entries)
        })
        .map_err(map_lfs)?;
        out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
        Ok(out)
    }

    /// Reads a whole file. `Ok(None)` means it does not exist.
    pub fn read(&mut self, file: &str) -> Result<Option<Vec<u8>>, FsError> {
        let path = to_path(file)?;
        let result = self.with_fs(|fs| {
            fs.open_file_and_then(&path, |f| {
                let len = f.len()?;
                let mut buf = alloc::vec![0u8; len];
                let mut off = 0usize;
                while off < len {
                    let n = f.read(&mut buf[off..])?;
                    if n == 0 {
                        break;
                    }
                    off += n;
                }
                buf.truncate(off);
                Ok(buf)
            })
        });
        match result {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e == LfsError::NO_SUCH_ENTRY => Ok(None),
            Err(e) => Err(map_lfs(e)),
        }
    }

    /// Writes a whole file (creating or replacing it) and any missing parent directories.
    pub fn write(&mut self, file: &str, data: &[u8]) -> Result<(), FsError> {
        let path = to_path(file)?;
        self.with_fs(|fs| {
            ensure_parents(fs, file)?;
            fs.open_file_with_options_and_then(
                |o| o.write(true).create(true).truncate(true),
                &path,
                |f| write_all(f, data),
            )
        })
        .map_err(map_lfs)
    }

    /// Appends to a file, creating it (and its parents) if needed. Existing bytes are never
    /// rewritten, so an interrupted append can only lose the bytes being written.
    pub fn append(&mut self, file: &str, data: &[u8]) -> Result<(), FsError> {
        let path = to_path(file)?;
        self.with_fs(|fs| {
            ensure_parents(fs, file)?;
            fs.open_file_with_options_and_then(
                |o| o.write(true).create(true).append(true),
                &path,
                |f| write_all(f, data),
            )
        })
        .map_err(map_lfs)
    }

    /// Deletes a file, or a directory together with everything inside it.
    pub fn remove(&mut self, entry: &str) -> Result<(), FsError> {
        let path = to_path(entry)?;
        self.with_fs(|fs| {
            let meta = fs.metadata(&path)?;
            if meta.is_dir() {
                fs.remove_dir_all(&path)
            } else {
                fs.remove(&path)
            }
        })
        .map_err(map_lfs)
    }

    /// Renames or moves a file or directory. Fails if `to` already exists.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), FsError> {
        let from_path = to_path(from)?;
        let to_path_buf = to_path(to)?;
        self.with_fs(|fs| {
            if fs.exists(&to_path_buf) {
                return Err(LfsError::ENTRY_ALREADY_EXISTED);
            }
            ensure_parents(fs, to)?;
            fs.rename(&from_path, &to_path_buf)
        })
        .map_err(map_lfs)
    }

    /// Bytes available for new data on the volume.
    pub fn free_bytes(&mut self) -> Result<u64, FsError> {
        let free = self
            .with_fs(|fs| fs.available_space())
            .map_err(map_lfs)?;
        Ok(free as u64)
    }

    /// Total capacity of the volume in bytes.
    pub fn total_bytes(&self) -> u64 {
        (FS_SECTORS as u64) * (FlashStorage::SECTOR_SIZE as u64)
    }

    /// Mounts the volume for one operation and runs `f` against it.
    fn with_fs<R>(
        &mut self,
        f: impl FnOnce(&Filesystem<'_, FlashBlockDevice>) -> Result<R, LfsError>,
    ) -> Result<R, LfsError> {
        let fs = Filesystem::mount(&mut *self.alloc, &mut self.device)?;
        f(&fs)
    }
}

/// Converts an app path such as `"/DATA/BATTERY.LOG"` to a LittleFS path.
fn to_path(path: &str) -> Result<PathBuf, FsError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(FsError::Invalid);
    }
    let with_root = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        alloc::format!("/{trimmed}")
    };
    PathBuf::try_from(with_root.as_str()).map_err(|_| FsError::Invalid)
}

/// Creates every parent directory of `path` that does not exist yet.
fn ensure_parents(fs: &Filesystem<'_, FlashBlockDevice>, path: &str) -> Result<(), LfsError> {
    let trimmed = path.trim_start_matches('/');
    let mut parts: Vec<&str> = trimmed.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 1 {
        return Ok(());
    }
    parts.pop();
    let mut so_far = String::new();
    for part in parts {
        so_far.push('/');
        so_far.push_str(part);
        let dir = PathBuf::try_from(so_far.as_str()).map_err(|_| LfsError::INVALID)?;
        match fs.create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e == LfsError::ENTRY_ALREADY_EXISTED => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes every byte of `data` through an open LittleFS file.
fn write_all(file: &File<'_, '_, FlashBlockDevice>, data: &[u8]) -> Result<(), LfsError> {
    let mut off = 0usize;
    while off < data.len() {
        let n = file.write(&data[off..])?;
        if n == 0 {
            return Err(LfsError::IO);
        }
        off += n;
    }
    Ok(())
}

fn map_lfs(e: LfsError) -> FsError {
    if e == LfsError::NO_SUCH_ENTRY {
        FsError::NotFound
    } else if e == LfsError::ENTRY_ALREADY_EXISTED {
        FsError::AlreadyExists
    } else if e == LfsError::NO_SPACE {
        FsError::NoSpace
    } else if e == LfsError::CORRUPTION {
        FsError::Corrupt
    } else if e == LfsError::INVALID || e == LfsError::FILENAME_TOO_LONG {
        FsError::Invalid
    } else {
        FsError::Io
    }
}
/// Lets the record logs (battery history, backups) run on the internal volume exactly as they
/// do on the microSD card. Names are the same `DIR/FILE` paths used on the card.
impl BlobStore for FlashFs {
    fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
        FlashFs::read(self, name).map_err(to_store_error)
    }

    fn write(&mut self, name: &str, data: &[u8]) -> Result<(), StoreError> {
        FlashFs::write(self, name, data).map_err(to_store_error)
    }

    fn append(&mut self, name: &str, data: &[u8]) -> Result<(), StoreError> {
        FlashFs::append(self, name, data).map_err(to_store_error)
    }

    fn remove(&mut self, name: &str) -> Result<(), StoreError> {
        match FlashFs::remove(self, name) {
            Ok(()) | Err(FsError::NotFound) => Ok(()),
            Err(e) => Err(to_store_error(e)),
        }
    }
}

fn to_store_error(e: FsError) -> StoreError {
    match e {
        FsError::NoSpace => StoreError::Full,
        FsError::Invalid => StoreError::BadName,
        FsError::Mount | FsError::Corrupt | FsError::Io => StoreError::NoMedium,
        FsError::NotFound | FsError::AlreadyExists => StoreError::Io,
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
