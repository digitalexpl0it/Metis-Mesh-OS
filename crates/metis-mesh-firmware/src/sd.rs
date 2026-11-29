//! microSD card over the shared SPI2 bus (CS = GPIO39), FAT via `embedded-sdmmc` 0.8.
//!
//! Bus sharing: the LCD (GPIO12), LoRa (GPIO9), and SD (GPIO39) all sit on SPI2 behind a
//! `RefCell`, each with its own chip select. Every SD operation:
//!   1. drops the bus clock to 20 MHz (card init is done at 400 kHz),
//!   2. runs its transactions, and
//!   3. restores the 40 MHz LCD clock before returning, so the display never sees a slow bus.
//!
//! Hot-swap: the card has no reliable card-detect in this build, so [`SdService::poll`]
//! acts as a heartbeat. If a mounted card starts failing, the volume manager is rebuilt and
//! the card re-initialised on the next poll. A removed card is reported as absent, and a
//! newly inserted card mounts on a later poll.

use alloc::{format, string::String, vec::Vec};
use core::cell::RefCell;

use embedded_hal_bus::spi::{NoDelay, RefCellDevice};
use embedded_sdmmc::{
    Error as FsError, Mode, RawDirectory, RawFile, RawVolume, SdCard, TimeSource, Timestamp,
    VolumeIdx, VolumeManager,
};
use esp_hal::{
    delay::Delay,
    gpio::Output,
    spi::master::{Config as SpiConfig, SpiDmaBus},
    time::RateExtU32,
    Blocking,
};
use metis_mesh_core::store::{BlobStore, StoreError};

/// Card initialisation clock (the SD spec requires 100–400 kHz during init).
const INIT_HZ: u32 = 400_000;
/// Data-transfer clock. Conservative for jumper-wired SD slots.
const RUN_HZ: u32 = 20_000_000;
/// The LCD's clock on the shared bus (see `main.rs`).
const LCD_HZ: u32 = 40_000_000;
/// Read chunk size. Matches a FAT sector and keeps stack use small.
const CHUNK: usize = 512;

pub type SharedSpi<'a> = RefCell<SpiDmaBus<'a, Blocking>>;
type Device<'b, 'a> = RefCellDevice<'b, SpiDmaBus<'a, Blocking>, Output<'a>, NoDelay>;
type Card<'b, 'a> = SdCard<Device<'b, 'a>, Delay>;
type Vmgr<'b, 'a> = VolumeManager<Card<'b, 'a>, FatClock>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdError {
    /// No card is inserted or it has not been mounted.
    NoCard,
    /// The card did not respond or failed initialisation.
    Card,
    /// The SPI bus was busy (should not happen in the single-threaded loop).
    Busy,
    /// The file or directory does not exist.
    NotFound,
    /// The card reported an I/O failure mid-transfer.
    Io,
    /// The card is full.
    Full,
    /// The partition is not FAT or has no volume 0.
    Format,
    /// A name or path is not valid 8.3 FAT.
    BadPath,
    /// Any other filesystem error.
    Fs,
}

/// Mount-state transitions reported by [`SdService::poll`], so the UI can update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdEvent {
    NoChange,
    Mounted,
    Removed,
}

/// Fixed timestamp for FAT entries. There is no RTC yet; GNSS time sync (Phase 5) will
/// replace this. FAT timestamps are informational only, so this is safe.
pub struct FatClock;

impl TimeSource for FatClock {
    fn get_timestamp(&self) -> Timestamp {
        Timestamp {
            year_since_1970: 56, // 2026
            zero_indexed_month: 10,
            zero_indexed_day: 26,
            hours: 12,
            minutes: 0,
            seconds: 0,
        }
    }
}

/// One entry from [`SdService::list_dir`]. `name` is the 8.3 name as stored on the card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirFile {
    pub name: String,
    pub size: u32,
}

/// One directory or file entry from [`SdService::list_entries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: String,
    pub size: u32,
    pub is_dir: bool,
}

pub struct SdService<'b, 'a> {
    bus: &'b SharedSpi<'a>,
    vmgr: Option<Vmgr<'b, 'a>>,
    mounted: bool,
    capacity: u64,
}

impl<'b, 'a> SdService<'b, 'a> {
    pub fn new(bus: &'b SharedSpi<'a>, cs: Output<'a>) -> Result<Self, SdError> {
        let device = RefCellDevice::new_no_delay(bus, cs).map_err(|_| SdError::Busy)?;
        let card = SdCard::new(device, Delay::new());
        Ok(Self {
            bus,
            vmgr: Some(VolumeManager::new(card, FatClock)),
            mounted: false,
            capacity: 0,
        })
    }

    pub fn is_mounted(&self) -> bool {
        self.mounted
    }

    /// Heartbeat, called every few seconds from the main loop. Mounts a card that
    /// appeared, or drops one that stopped responding.
    pub fn poll(&mut self) -> SdEvent {
        if self.mounted {
            match self.probe() {
                Ok(()) => SdEvent::NoChange,
                Err(_) => {
                    self.drop_mount();
                    SdEvent::Removed
                }
            }
        } else {
            match self.try_mount() {
                Ok(()) => SdEvent::Mounted,
                Err(_) => {
                    self.drop_mount();
                    SdEvent::NoChange
                }
            }
        }
    }

    fn try_mount(&mut self) -> Result<(), SdError> {
        let result = self.mount_inner();
        // Hand the bus back to the LCD clock whether or not the card mounted.
        let restored = self.restore_bus();
        result.and(restored)?;
        self.mounted = true;
        Ok(())
    }

    fn mount_inner(&mut self) -> Result<(), SdError> {
        self.set_bus_hz(INIT_HZ)?;
        let vm = self.vmgr.as_mut().ok_or(SdError::Busy)?;
        // num_bytes() triggers card initialisation (CMD0/8/55/41, CID/CSD).
        let bytes = vm.device().num_bytes().map_err(|_| SdError::Card)?;
        self.set_bus_hz(RUN_HZ)?;
        let vm = self.vmgr.as_mut().ok_or(SdError::Busy)?;
        let vol = fs(vm.open_raw_volume(VolumeIdx(0)))?;
        fs(vm.close_volume(vol))?;
        self.capacity = bytes;
        Ok(())
    }

    /// Card capacity in bytes, as reported at the last successful mount.
    pub fn capacity_bytes(&self) -> u64 {
        self.capacity
    }

    /// Opens volume 0 and closes it again. A failure means the card is gone or broken.
    fn probe(&mut self) -> Result<(), SdError> {
        self.run(|vm| {
            let vol = fs(vm.open_raw_volume(VolumeIdx(0)))?;
            fs(vm.close_volume(vol))
        })
    }

    /// Discards the volume manager and rebuilds it, so the next access re-initialises the card.
    fn drop_mount(&mut self) {
        self.mounted = false;
        if let Some(vm) = self.vmgr.take() {
            let (card, clock) = vm.free();
            card.mark_card_uninit();
            self.vmgr = Some(VolumeManager::new(card, clock));
        }
    }

    fn set_bus_hz(&self, hz: u32) -> Result<(), SdError> {
        let mut spi = self.bus.try_borrow_mut().map_err(|_| SdError::Busy)?;
        spi.apply_config(&SpiConfig::default().with_frequency(hz.Hz()))
            .map_err(|_| SdError::Busy)
    }

    fn restore_bus(&self) -> Result<(), SdError> {
        self.set_bus_hz(LCD_HZ)
    }

    /// Runs a filesystem operation at the data clock and restores the LCD clock afterwards.
    /// A card-level failure drops the mount so the next poll re-initialises it.
    fn run<T>(
        &mut self,
        op: impl FnOnce(&mut Vmgr<'b, 'a>) -> Result<T, SdError>,
    ) -> Result<T, SdError> {
        if !self.mounted {
            return Err(SdError::NoCard);
        }
        self.set_bus_hz(RUN_HZ)?;
        let result = match self.vmgr.as_mut() {
            Some(vm) => op(vm),
            None => Err(SdError::Busy),
        };
        let _ = self.restore_bus();
        if let Err(SdError::Card | SdError::Io) = result {
            self.drop_mount();
        }
        result
    }

    /// Reads a whole file. `Ok(None)` means it does not exist. Paths use `/` separators
    /// and 8.3 names, for example `DATA/BATTA.BIN`.
    pub fn read_file(&mut self, path: &str) -> Result<Option<Vec<u8>>, SdError> {
        let (dirs, name) = split_path(path)?;
        self.run(|vm| {
            let vol = fs(vm.open_raw_volume(VolumeIdx(0)))?;
            let result = with_dir(vm, vol, &dirs, |vm, dir| {
                match vm.open_file_in_dir(dir, name, Mode::ReadOnly) {
                    Ok(file) => read_and_close(vm, file).map(Some),
                    Err(FsError::NotFound) => Ok(None),
                    Err(e) => Err(map_fs(e)),
                }
            });
            let _ = vm.close_volume(vol);
            // A missing parent folder (for example `DATA/` on a fresh card) means the file
            // does not exist, not that the card failed.
            match result {
                Err(SdError::NotFound) => Ok(None),
                other => other,
            }
        })
    }

    /// Reads up to `buf.len()` bytes starting at `offset`, returning how many were read
    /// (fewer only at end of file). Used to stream large images without loading them whole.
    pub fn read_at(&mut self, path: &str, offset: u32, buf: &mut [u8]) -> Result<usize, SdError> {
        let (dirs, name) = split_path(path)?;
        self.run(|vm| {
            let vol = fs(vm.open_raw_volume(VolumeIdx(0)))?;
            let result = with_dir(vm, vol, &dirs, |vm, dir| {
                let file = fs(vm.open_file_in_dir(dir, name, Mode::ReadOnly))?;
                let read = seek_and_read(vm, file, offset, buf);
                let closed = fs(vm.close_file(file));
                let count = read?;
                closed?;
                Ok(count)
            });
            let _ = vm.close_volume(vol);
            result
        })
    }

    /// Writes a whole file, creating the directories on the way. The write is **not**
    /// atomic on FAT. Use [`metis_mesh_core::store::AtomicBlob`] for crash-safe state.
    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<(), SdError> {
        let (dirs, name) = split_path(path)?;
        self.run(|vm| {
            let vol = fs(vm.open_raw_volume(VolumeIdx(0)))?;
            let result = ensure_dirs(vm, vol, &dirs).and_then(|()| {
                with_dir(vm, vol, &dirs, |vm, dir| {
                    let file = fs(vm.open_file_in_dir(dir, name, Mode::ReadWriteCreateOrTruncate))?;
                    let written = write_all(vm, file, data);
                    let closed = fs(vm.close_file(file));
                    written.and(closed)
                })
            });
            let _ = vm.close_volume(vol);
            result
        })
    }

    /// Appends to a file, creating it (and its directories) if needed. Existing bytes are
    /// never rewritten, so an interrupted append can only leave a torn tail at the end.
    pub fn append_file(&mut self, path: &str, data: &[u8]) -> Result<(), SdError> {
        let (dirs, name) = split_path(path)?;
        self.run(|vm| {
            let vol = fs(vm.open_raw_volume(VolumeIdx(0)))?;
            let result = ensure_dirs(vm, vol, &dirs).and_then(|()| {
                with_dir(vm, vol, &dirs, |vm, dir| {
                    let file = fs(vm.open_file_in_dir(dir, name, Mode::ReadWriteCreateOrAppend))?;
                    let written = write_all(vm, file, data);
                    let closed = fs(vm.close_file(file));
                    written.and(closed)
                })
            });
            let _ = vm.close_volume(vol);
            result
        })
    }

    /// Lists the plain files in a directory (sub-directories are skipped). A missing
    /// directory is `Err(SdError::NotFound)`, so callers can treat it as empty.
    pub fn list_dir(&mut self, path: &str) -> Result<Vec<DirFile>, SdError> {
        let dirs: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        self.run(|vm| {
            let vol = fs(vm.open_raw_volume(VolumeIdx(0)))?;
            let result = with_dir(vm, vol, &dirs, |vm, dir| {
                let mut out = Vec::new();
                fs(vm.iterate_dir(dir, |entry| {
                    if !entry.attributes.is_directory() {
                        out.push(DirFile {
                            name: format!("{}", entry.name),
                            size: entry.size,
                        });
                    }
                }))?;
                Ok(out)
            });
            let _ = vm.close_volume(vol);
            result
        })
    }

    /// Lists both subdirectories and files in `path` (skipping `.` and `..`), sorted
    /// directories-first then by name.
    pub fn list_entries(&mut self, path: &str) -> Result<Vec<DirEntryInfo>, SdError> {
        let dirs: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        self.run(|vm| {
            let vol = fs(vm.open_raw_volume(VolumeIdx(0)))?;
            let result = with_dir(vm, vol, &dirs, |vm, dir| {
                let mut out = Vec::new();
                fs(vm.iterate_dir(dir, |entry| {
                    let name = format!("{}", entry.name);
                    if name == "." || name == ".." || entry.attributes.is_volume() {
                        return;
                    }
                    out.push(DirEntryInfo {
                        name,
                        size: entry.size,
                        is_dir: entry.attributes.is_directory(),
                    });
                }))?;
                out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
                Ok(out)
            });
            let _ = vm.close_volume(vol);
            result
        })
    }

    /// Fast 2-level sum of file bytes on the card (root + immediate subdirectories).
    pub fn used_bytes_shallow(&mut self) -> u64 {
        let Ok(root) = self.list_entries("") else {
            return 0;
        };
        let mut total: u64 = 0;
        let mut subdirs: Vec<String> = Vec::new();
        for e in root {
            if e.is_dir {
                subdirs.push(e.name);
            } else {
                total = total.saturating_add(u64::from(e.size));
            }
        }
        for sub in subdirs.iter().take(16) {
            if let Ok(children) = self.list_entries(sub) {
                for c in children {
                    if !c.is_dir {
                        total = total.saturating_add(u64::from(c.size));
                    }
                }
            }
        }
        total
    }

    /// Locates and loads a WADAMESH-compatible `emoji.pack` from `/emoji/` or `/` on the
    /// microSD card (matching FAT32 8.3 aliases such as `EMOJI~1.PAC`, `EMOJI.PAC`, `EMOJI.PCK`).
    pub fn load_emoji_pack(&mut self) -> Option<Vec<u8>> {
        let max_bytes = metis_mesh_core::emoji_pack::MAX_PACK_BYTES as u32;
        for dir in ["EMOJI", ""] {
            let Ok(files) = self.list_dir(dir) else {
                continue;
            };
            for f in files {
                if f.size < 32 || f.size > max_bytes {
                    continue;
                }
                let upper = f.name.to_ascii_uppercase();
                let is_pack = upper.starts_with("EMOJI")
                    && (upper.ends_with(".PAC") || upper.ends_with(".PCK"));
                if !is_pack {
                    continue;
                }
                let path = if dir.is_empty() {
                    f.name.clone()
                } else {
                    format!("{}/{}", dir, f.name)
                };
                if let Ok(Some(bytes)) = self.read_file(&path) {
                    return Some(bytes);
                }
            }
        }
        None
    }

    /// Deletes a file. Missing files are not an error.
    pub fn remove_file(&mut self, path: &str) -> Result<(), SdError> {
        let (dirs, name) = split_path(path)?;
        self.run(|vm| {
            let vol = fs(vm.open_raw_volume(VolumeIdx(0)))?;
            let result = with_dir(vm, vol, &dirs, |vm, dir| match vm.delete_file_in_dir(dir, name) {
                Ok(()) | Err(FsError::NotFound) => Ok(()),
                Err(e) => Err(map_fs(e)),
            });
            let _ = vm.close_volume(vol);
            result
        })
    }
}

/// Adapts the card to the core crate's storage contract. Blob names are `/`-separated paths.
impl BlobStore for SdService<'_, '_> {
    fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
        self.read_file(name).map_err(to_store_error)
    }

    fn write(&mut self, name: &str, data: &[u8]) -> Result<(), StoreError> {
        self.write_file(name, data).map_err(to_store_error)
    }

    fn append(&mut self, name: &str, data: &[u8]) -> Result<(), StoreError> {
        self.append_file(name, data).map_err(to_store_error)
    }

    fn remove(&mut self, name: &str) -> Result<(), StoreError> {
        self.remove_file(name).map_err(to_store_error)
    }
}

fn to_store_error(e: SdError) -> StoreError {
    match e {
        SdError::NoCard | SdError::Card => StoreError::NoMedium,
        SdError::Full => StoreError::Full,
        SdError::BadPath => StoreError::BadName,
        SdError::NotFound => StoreError::Io, // callers map NotFound to `None` before this
        SdError::Busy | SdError::Io | SdError::Format | SdError::Fs => StoreError::Io,
    }
}

/// Maps an `embedded-sdmmc` error to ours. Keeps the mapping in one place.
fn map_fs<E: core::fmt::Debug>(e: FsError<E>) -> SdError {
    match e {
        FsError::NotFound => SdError::NotFound,
        FsError::DeviceError(_) => SdError::Io,
        FsError::DiskFull | FsError::NotEnoughSpace | FsError::AllocationError => SdError::Full,
        FsError::NoSuchVolume | FsError::FormatError(_) | FsError::UnterminatedFatChain => {
            SdError::Format
        }
        FsError::FilenameError(_) | FsError::ConversionError => SdError::BadPath,
        _ => SdError::Fs,
    }
}

fn fs<T, E: core::fmt::Debug>(r: Result<T, FsError<E>>) -> Result<T, SdError> {
    r.map_err(map_fs)
}

/// Splits `DIR/SUB/NAME.EXT` into (`["DIR", "SUB"]`, `"NAME.EXT"`), rejecting empty parts.
fn split_path(path: &str) -> Result<(Vec<&str>, &str), SdError> {
    let mut parts: Vec<&str> = path.split('/').collect();
    let name = parts.pop().ok_or(SdError::BadPath)?;
    if name.is_empty() || parts.iter().any(|p| p.is_empty()) {
        return Err(SdError::BadPath);
    }
    Ok((parts, name))
}

/// Walks `dirs` from the root and runs `f` in the innermost directory. Every handle opened
/// along the way is closed, including on error.
fn with_dir<'b, 'a, T>(
    vm: &mut Vmgr<'b, 'a>,
    vol: RawVolume,
    dirs: &[&str],
    f: impl FnOnce(&mut Vmgr<'b, 'a>, RawDirectory) -> Result<T, SdError>,
) -> Result<T, SdError> {
    let mut dir = fs(vm.open_root_dir(vol))?;
    for comp in dirs {
        let next = vm.open_dir(dir, *comp);
        let _ = vm.close_dir(dir);
        dir = fs(next)?;
    }
    let result = f(vm, dir);
    let _ = vm.close_dir(dir);
    result
}

/// Creates each directory in `dirs` if it is missing. Existing directories are fine.
fn ensure_dirs<'b, 'a>(
    vm: &mut Vmgr<'b, 'a>,
    vol: RawVolume,
    dirs: &[&str],
) -> Result<(), SdError> {
    let mut dir = fs(vm.open_root_dir(vol))?;
    for comp in dirs {
        match vm.make_dir_in_dir(dir, *comp) {
            Ok(()) | Err(FsError::DirAlreadyExists) | Err(FsError::FileAlreadyExists) => {}
            Err(e) => {
                let _ = vm.close_dir(dir);
                return Err(map_fs(e));
            }
        }
        let next = vm.open_dir(dir, *comp);
        let _ = vm.close_dir(dir);
        dir = fs(next)?;
    }
    let _ = vm.close_dir(dir);
    Ok(())
}

fn read_and_close<'b, 'a>(vm: &mut Vmgr<'b, 'a>, file: RawFile) -> Result<Vec<u8>, SdError> {
    let read = read_to_end(vm, file);
    let closed = fs(vm.close_file(file));
    let data = read?;
    closed?;
    Ok(data)
}

fn read_to_end<'b, 'a>(vm: &mut Vmgr<'b, 'a>, file: RawFile) -> Result<Vec<u8>, SdError> {
    let len = fs(vm.file_length(file))? as usize;
    let mut out = Vec::with_capacity(len);
    let mut chunk = [0u8; CHUNK];
    loop {
        let n = fs(vm.read(file, &mut chunk))?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(out)
}

fn seek_and_read<'b, 'a>(
    vm: &mut Vmgr<'b, 'a>,
    file: RawFile,
    offset: u32,
    buf: &mut [u8],
) -> Result<usize, SdError> {
    fs(vm.file_seek_from_start(file, offset))?;
    let mut total = 0;
    while total < buf.len() {
        let n = fs(vm.read(file, &mut buf[total..]))?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

fn write_all<'b, 'a>(vm: &mut Vmgr<'b, 'a>, file: RawFile, data: &[u8]) -> Result<(), SdError> {
    for chunk in data.chunks(CHUNK) {
        fs(vm.write(file, chunk))?;
    }
    fs(vm.flush_file(file))
}
