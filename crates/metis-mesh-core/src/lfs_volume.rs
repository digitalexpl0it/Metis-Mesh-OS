//! Browsable LittleFS volume over any [`littlefs2::driver::Storage`].
//!
//! This is the internal-flash filesystem behind `/flash` in the Files app. It holds battery
//! history, encrypted backups, and anything else a user can browse, so the device works with no
//! microSD card inserted. The firmware supplies the flash device (`esp-storage`); this module
//! holds the policy and the file operations, so it can be tested on the host against RAM.
//!
//! The volume is mounted per operation rather than held open, so no filesystem state survives
//! across the render loop and a failed operation cannot leave a half-open handle behind.
//!
//! # Formatting policy
//!
//! Formatting destroys data, so [`LfsVolume::init`] only formats in two cases:
//!
//! - the region is blank (never written, or erased), which holds no data to lose;
//! - the region is not a valid volume **and** no "formatted" marker was recorded, which is what
//!   an interrupted first format looks like.
//!
//! A region that is not a valid volume but has the marker means something damaged a volume that
//! used to work. That returns [`FsError::Corrupt`] and leaves the bytes alone, so a transient
//! read error or a bad sector cannot silently erase every backup.

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use littlefs2::driver::Storage;
use littlefs2::fs::{Allocation, File, Filesystem};
use littlefs2::io::Error as LfsError;
use littlefs2::path::PathBuf;

use crate::store::{BlobStore, StoreError};

/// Directories created on a freshly formatted volume, mirroring the microSD layout.
pub const DEFAULT_DIRS: [&str; 2] = ["DATA", "BACKUPS"];

/// Bytes at the start of the region probed to decide whether it was ever written. LittleFS
/// keeps its metadata pair in the first two blocks, so a formatted volume is never blank there.
const BLANK_PROBE_BLOCKS: usize = 2;

/// Errors surfaced to the Files app and the battery/backup writers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    /// The region could not be formatted.
    Mount,
    NotFound,
    AlreadyExists,
    NoSpace,
    /// The region holds a volume that used to work but no longer mounts. Nothing was erased.
    Corrupt,
    /// Underlying NOR flash read, write, or erase failed.
    Io,
    /// Path was empty, too long, or not valid for LittleFS.
    Invalid,
}

/// One entry from [`LfsVolume::list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u32,
}

/// What [`LfsVolume::init`] did, so the caller can record the marker and report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitOutcome {
    /// The volume was already valid. `needs_marker` means the caller should record it.
    Mounted { needs_marker: bool },
    /// The region was blank, or a first format was interrupted, so it was formatted now.
    Formatted,
}

/// Handle to a LittleFS volume. Owns the storage device and a heap-allocated LittleFS working
/// buffer, so it is cheap to keep in the main loop.
pub struct LfsVolume<S: Storage> {
    device: S,
    alloc: Box<Allocation<S>>,
}

impl<S: Storage> LfsVolume<S> {
    pub fn new(device: S) -> Self {
        Self {
            device,
            alloc: Box::new(Filesystem::<S>::allocate()),
        }
    }

    /// Gives back the storage device. Used by tests to simulate a power cycle.
    pub fn into_inner(self) -> S {
        self.device
    }

    /// Mounts the volume, formatting it only where the policy in the module docs allows.
    ///
    /// `marker_present` is whether the caller has recorded that this volume was formatted by
    /// the firmware. If it returns `Ok`, the caller should record the marker when the outcome
    /// says `needs_marker` or `Formatted`.
    pub fn init(&mut self, marker_present: bool) -> Result<InitOutcome, FsError> {
        if Filesystem::is_mountable(&mut self.device) {
            self.ensure_default_dirs()?;
            return Ok(InitOutcome::Mounted {
                needs_marker: !marker_present,
            });
        }
        let blank = self.region_is_blank()?;
        if !blank && marker_present {
            return Err(FsError::Corrupt);
        }
        self.reformat()?;
        Ok(InitOutcome::Formatted)
    }

    /// Erases the volume and creates the default directories. Destroys every file.
    pub fn reformat(&mut self) -> Result<(), FsError> {
        Filesystem::format(&mut self.device).map_err(|_| FsError::Mount)?;
        self.ensure_default_dirs()
    }

    /// True when the first [`BLANK_PROBE_BLOCKS`] blocks still read as erased flash.
    fn region_is_blank(&mut self) -> Result<bool, FsError> {
        let probe_len = (BLANK_PROBE_BLOCKS * S::BLOCK_SIZE).min(S::BLOCK_SIZE * S::BLOCK_COUNT);
        let mut buf = [0u8; 256];
        let mut off = 0usize;
        while off < probe_len {
            let n = buf.len().min(probe_len - off);
            self.device
                .read(off, &mut buf[..n])
                .map_err(|_| FsError::Io)?;
            if buf[..n].iter().any(|&b| b != 0xFF) {
                return Ok(false);
            }
            off += n;
        }
        Ok(true)
    }

    fn ensure_default_dirs(&mut self) -> Result<(), FsError> {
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
        .map_err(map_lfs)
    }

    /// Lists the entries of `dir` (for example `"/"` or `"/DATA"`), directories first, then by
    /// name. `.` and `..` are skipped.
    pub fn list(&mut self, dir: &str) -> Result<Vec<FsEntry>, FsError> {
        let path = to_path(dir)?;
        let mut out = self
            .with_fs(|fs| {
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
        self.read_prefix(file, usize::MAX)
    }

    /// Reads up to `max` bytes from the start of a file (headers, without loading the whole
    /// file). `Ok(None)` means it does not exist.
    pub fn read_prefix(&mut self, file: &str, max: usize) -> Result<Option<Vec<u8>>, FsError> {
        let path = to_path(file)?;
        let result = self.with_fs(|fs| {
            fs.open_file_and_then(&path, |f| {
                let len = f.len()?.min(max);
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

    /// Creates a directory and any missing parents. Existing directories are not an error.
    pub fn mkdir(&mut self, dir: &str) -> Result<(), FsError> {
        self.with_fs(|fs| {
            let mut so_far = String::new();
            for part in dir.split('/').filter(|p| !p.is_empty()) {
                so_far.push('/');
                so_far.push_str(part);
                let path = PathBuf::try_from(so_far.as_str()).map_err(|_| LfsError::INVALID)?;
                match fs.create_dir(&path) {
                    Ok(()) => {}
                    Err(e) if e == LfsError::ENTRY_ALREADY_EXISTED => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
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
        (S::BLOCK_COUNT as u64) * (S::BLOCK_SIZE as u64)
    }

    /// Mounts the volume for one operation and runs `f` against it.
    fn with_fs<R>(
        &mut self,
        f: impl FnOnce(&Filesystem<'_, S>) -> Result<R, LfsError>,
    ) -> Result<R, LfsError> {
        let fs = Filesystem::mount(&mut *self.alloc, &mut self.device)?;
        f(&fs)
    }
}

/// Lets the record logs (battery history, backups) run on the internal volume exactly as they
/// do on the microSD card. Names are the same `DIR/FILE` paths used on the card.
impl<S: Storage> BlobStore for LfsVolume<S> {
    fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
        LfsVolume::read(self, name).map_err(to_store_error)
    }

    fn write(&mut self, name: &str, data: &[u8]) -> Result<(), StoreError> {
        LfsVolume::write(self, name, data).map_err(to_store_error)
    }

    fn append(&mut self, name: &str, data: &[u8]) -> Result<(), StoreError> {
        LfsVolume::append(self, name, data).map_err(to_store_error)
    }

    fn remove(&mut self, name: &str) -> Result<(), StoreError> {
        match LfsVolume::remove(self, name) {
            Ok(()) | Err(FsError::NotFound) => Ok(()),
            Err(e) => Err(to_store_error(e)),
        }
    }
}

/// Maps a volume error onto the store error the record logs understand. `NoMedium` is reserved
/// for a card that was removed, so flash failures are always reported as `Io` or `Full`.
fn to_store_error(e: FsError) -> StoreError {
    match e {
        FsError::NoSpace => StoreError::Full,
        FsError::Invalid => StoreError::BadName,
        FsError::Mount
        | FsError::NotFound
        | FsError::AlreadyExists
        | FsError::Corrupt
        | FsError::Io => StoreError::Io,
    }
}

/// Converts an app path such as `"/DATA/BATTA.LOG"` to a LittleFS path.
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
fn ensure_parents<S: Storage>(fs: &Filesystem<'_, S>, path: &str) -> Result<(), LfsError> {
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
fn write_all<S: Storage>(file: &File<'_, '_, S>, data: &[u8]) -> Result<(), LfsError> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SegmentedLog;
    use alloc::vec;
    use typenum::{U16, U512};

    const BLOCK: usize = 4096;
    const BLOCKS: usize = 64;

    /// NOR-style RAM flash: erased bytes read `0xFF`, programming can only clear bits, and
    /// erase restores `0xFF`. `writes_left` simulates a power cut: once it reaches zero, every
    /// further write or erase fails, while reads keep working as they would after a reboot.
    struct RamFlash {
        data: Vec<u8>,
        writes_left: Option<u32>,
        /// Program and erase operations seen so far, including the ones refused by a cut.
        ops: u32,
    }

    impl RamFlash {
        fn blank() -> Self {
            Self {
                data: vec![0xFF; BLOCK * BLOCKS],
                writes_left: None,
                ops: 0,
            }
        }

        /// Non-blank garbage in the metadata blocks: a region that is not a valid volume.
        fn damaged() -> Self {
            let mut s = Self::blank();
            let mut x: u32 = 0x1234_5678;
            for b in s.data[..BLOCK * 2].iter_mut() {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                *b = (x & 0xFE) as u8; // never 0xFF, so the region is clearly not blank
            }
            s
        }

        fn spend_write(&mut self) -> Result<(), LfsError> {
            self.ops += 1;
            if let Some(left) = self.writes_left.as_mut() {
                if *left == 0 {
                    return Err(LfsError::IO);
                }
                *left -= 1;
            }
            Ok(())
        }
    }

    impl Storage for RamFlash {
        const READ_SIZE: usize = 4;
        const WRITE_SIZE: usize = 4;
        const BLOCK_SIZE: usize = BLOCK;
        const BLOCK_COUNT: usize = BLOCKS;
        const BLOCK_CYCLES: isize = -1;
        type CACHE_SIZE = U512;
        type LOOKAHEAD_SIZE = U16;

        fn read(&mut self, off: usize, buf: &mut [u8]) -> Result<usize, LfsError> {
            buf.copy_from_slice(&self.data[off..off + buf.len()]);
            Ok(buf.len())
        }

        fn write(&mut self, off: usize, data: &[u8]) -> Result<usize, LfsError> {
            self.spend_write()?;
            for (dst, src) in self.data[off..off + data.len()].iter_mut().zip(data) {
                *dst &= *src;
            }
            Ok(data.len())
        }

        fn erase(&mut self, off: usize, len: usize) -> Result<usize, LfsError> {
            self.spend_write()?;
            self.data[off..off + len].fill(0xFF);
            Ok(len)
        }
    }

    fn fresh() -> LfsVolume<RamFlash> {
        let mut v = LfsVolume::new(RamFlash::blank());
        assert_eq!(v.init(false), Ok(InitOutcome::Formatted));
        v
    }

    fn names(v: &mut LfsVolume<RamFlash>, dir: &str) -> Vec<String> {
        v.list(dir).expect("list").into_iter().map(|e| e.name).collect()
    }

    #[test]
    fn blank_region_formats_and_creates_default_dirs() {
        let mut v = LfsVolume::new(RamFlash::blank());
        assert_eq!(v.init(false), Ok(InitOutcome::Formatted));
        assert_eq!(names(&mut v, "/"), vec!["BACKUPS".to_string(), "DATA".to_string()]);
    }

    #[test]
    fn valid_volume_mounts_and_asks_for_the_marker_when_missing() {
        let s = fresh().into_inner();
        let mut v = LfsVolume::new(s);
        assert_eq!(
            v.init(false),
            Ok(InitOutcome::Mounted { needs_marker: true })
        );
        assert_eq!(v.init(true), Ok(InitOutcome::Mounted { needs_marker: false }));
    }

    #[test]
    fn damaged_region_with_marker_is_refused_and_left_untouched() {
        let mut v = LfsVolume::new(RamFlash::damaged());
        let before = v.device.data.clone();
        assert_eq!(v.init(true), Err(FsError::Corrupt));
        assert_eq!(v.device.data, before, "a refused init must not erase anything");
    }

    #[test]
    fn damaged_region_without_marker_is_formatted_as_an_interrupted_first_format() {
        let mut v = LfsVolume::new(RamFlash::damaged());
        assert_eq!(v.init(false), Ok(InitOutcome::Formatted));
    }

    #[test]
    fn blank_region_with_marker_is_formatted_because_nothing_is_lost() {
        let mut v = LfsVolume::new(RamFlash::blank());
        assert_eq!(v.init(true), Ok(InitOutcome::Formatted));
    }

    #[test]
    fn existing_files_survive_a_reinit() {
        let mut v = fresh();
        v.write("/DATA/KEEP.TXT", b"keep me").expect("write");
        let mut v = LfsVolume::new(v.into_inner());
        assert_eq!(v.init(false), Ok(InitOutcome::Mounted { needs_marker: true }));
        assert_eq!(v.read("/DATA/KEEP.TXT").unwrap(), Some(b"keep me".to_vec()));
    }

    #[test]
    fn explicit_reformat_recovers_a_damaged_volume_and_erases_its_files() {
        let mut v = LfsVolume::new(RamFlash::damaged());
        assert_eq!(v.init(true), Err(FsError::Corrupt));

        v.reformat().expect("user-requested reformat");
        assert_eq!(v.init(true), Ok(InitOutcome::Mounted { needs_marker: false }));
        assert_eq!(names(&mut v, "/"), vec!["BACKUPS".to_string(), "DATA".to_string()]);
    }

    #[test]
    fn reformat_erases_existing_files_on_a_valid_volume() {
        let mut v = fresh();
        v.write("/DATA/OLD.TXT", b"old").expect("write");
        v.reformat().expect("reformat");
        assert_eq!(v.read("/DATA/OLD.TXT").unwrap(), None);
        assert!(names(&mut v, "/DATA").is_empty());
    }

    #[test]
    fn write_read_append_rename_and_remove() {
        let mut v = fresh();
        v.write("/DATA/A.TXT", b"hello").expect("write");
        assert_eq!(v.read("/DATA/A.TXT").unwrap(), Some(b"hello".to_vec()));

        v.append("/DATA/A.TXT", b" world").expect("append");
        assert_eq!(v.read("/DATA/A.TXT").unwrap(), Some(b"hello world".to_vec()));

        let entries = v.list("/DATA").expect("list");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "A.TXT");
        assert_eq!(entries[0].size, 11);
        assert!(!entries[0].is_dir);

        v.rename("/DATA/A.TXT", "/DATA/B.TXT").expect("rename");
        assert_eq!(v.read("/DATA/A.TXT").unwrap(), None);
        assert_eq!(v.read("/DATA/B.TXT").unwrap(), Some(b"hello world".to_vec()));

        v.write("/DATA/C.TXT", b"c").expect("write");
        assert_eq!(v.rename("/DATA/B.TXT", "/DATA/C.TXT"), Err(FsError::AlreadyExists));

        v.remove("/DATA").expect("remove dir");
        assert_eq!(v.list("/DATA"), Err(FsError::NotFound));
    }

    #[test]
    fn missing_file_reads_as_none_and_free_space_shrinks_on_write() {
        let mut v = fresh();
        assert_eq!(v.read("/DATA/NOPE.TXT").unwrap(), None);
        let free_before = v.free_bytes().expect("free");
        v.write("/DATA/BIG.BIN", &vec![7u8; 64 * 1024]).expect("write");
        let free_after = v.free_bytes().expect("free");
        assert!(free_after + 60 * 1024 <= free_before, "{free_before} -> {free_after}");
        assert_eq!(v.total_bytes(), (BLOCK * BLOCKS) as u64);
    }

    #[test]
    fn record_log_round_trips_across_a_remount() {
        let mut v = fresh();
        {
            let mut log = SegmentedLog::new(&mut v, "DATA/BATTA.LOG", "DATA/BATTB.LOG", 32 * 1024);
            log.open().expect("open");
            log.append(b"one").expect("append");
            log.append(b"two").expect("append");
        }
        let mut v = LfsVolume::new(v.into_inner());
        assert_eq!(v.init(true), Ok(InitOutcome::Mounted { needs_marker: false }));
        let mut log = SegmentedLog::new(&mut v, "DATA/BATTA.LOG", "DATA/BATTB.LOG", 32 * 1024);
        log.open().expect("reopen");
        assert_eq!(log.records(), &[b"one".to_vec(), b"two".to_vec()]);
    }

    #[test]
    fn record_log_rotates_and_keeps_the_newest_records_in_order() {
        let mut v = fresh();
        let payloads: Vec<Vec<u8>> = (0..60u8).map(|i| vec![i; 20]).collect();
        {
            let mut log = SegmentedLog::new(&mut v, "DATA/BATTA.LOG", "DATA/BATTB.LOG", 256);
            log.open().expect("open");
            for p in &payloads {
                log.append(p).expect("append");
            }
        }
        let mut v = LfsVolume::new(v.into_inner());
        v.init(true).expect("mount");
        let mut log = SegmentedLog::new(&mut v, "DATA/BATTA.LOG", "DATA/BATTB.LOG", 256);
        log.open().expect("reopen");
        let kept = log.records().to_vec();
        assert!(!kept.is_empty());
        assert!(kept.len() < payloads.len(), "old segments are recycled");
        assert_eq!(kept.last(), payloads.last());
        let tail = &payloads[payloads.len() - kept.len()..];
        assert_eq!(kept.as_slice(), tail, "records are the newest run, in order");
    }

    /// A power cut at every point during an overwrite must leave the file either as it was or
    /// as it was being written. It must never leave the volume unmountable or the file empty.
    #[test]
    fn power_cut_during_overwrite_keeps_old_or_new_contents() {
        // Multi-block payloads, so the overwrite is several flash operations and the sweep covers
        // cuts inside the data writes and the metadata commit, not just at the start.
        let original = alloc::vec![b'o'; 300];
        let replacement = alloc::vec![b'r'; 9000];

        // Count the operations an uninterrupted overwrite needs, so the sweep covers every point.
        let mut v = fresh();
        v.write("/DATA/A.TXT", &original).expect("seed");
        let dev = v.into_inner();
        let ops_before = dev.ops;
        let mut v = LfsVolume::new(dev);
        v.write("/DATA/A.TXT", &replacement).expect("clean overwrite");
        let total_ops = v.into_inner().ops - ops_before;
        assert!(total_ops >= 3, "an overwrite should take several operations, got {total_ops}");

        let mut saw_original = false;
        let mut saw_replacement = false;
        for cut_after in 0..=total_ops {
            let mut v = fresh();
            v.write("/DATA/A.TXT", &original).expect("seed");

            let mut dev = v.into_inner();
            dev.writes_left = Some(cut_after);
            let mut v = LfsVolume::new(dev);
            let _ = v.write("/DATA/A.TXT", &replacement);

            let mut dev = v.into_inner();
            dev.writes_left = None; // power back on
            let mut v = LfsVolume::new(dev);
            assert_eq!(
                v.init(true),
                Ok(InitOutcome::Mounted { needs_marker: false }),
                "volume must still mount after a cut after {cut_after} operations"
            );
            let got = v
                .read("/DATA/A.TXT")
                .expect("read after cut")
                .expect("file must exist after cut");
            if got == original {
                saw_original = true;
            } else if got == replacement {
                saw_replacement = true;
            } else {
                panic!(
                    "cut after {cut_after} operations left {:?}",
                    String::from_utf8_lossy(&got)
                );
            }
        }
        assert!(saw_original, "an early cut should keep the original file");
        assert!(saw_replacement, "an uncut overwrite should land the new file");
    }
}
