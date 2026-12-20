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

use embedded_hal::spi::{Operation, SpiDevice};
use embedded_hal_bus::spi::{NoDelay, RefCellDevice};
use embedded_sdmmc::{
    sdcard::AcquireOpts, Block, BlockDevice, BlockIdx, Error as FsError, Mode, RawDirectory,
    RawFile, RawVolume, SdCard, TimeSource, Timestamp, VolumeIdx, VolumeManager,
};
use esp_hal::{
    delay::Delay,
    gpio::Output,
    spi::master::{Config as SpiConfig, SpiDma},
    time::Rate,
    Blocking,
};
use metis_mesh_core::fat32::{self, SectorWriter};
use metis_mesh_core::store::{BlobStore, StoreError};

/// Card initialisation clock (the SD spec requires 100–400 kHz during init).
const INIT_HZ: u32 = 400_000;
/// Data-transfer clock. Conservative for jumper-wired SD slots.
const RUN_HZ: u32 = 20_000_000;
/// The LCD's clock on the shared bus (see `main.rs`).
const LCD_HZ: u32 = 40_000_000;
/// Read chunk size. Matches a FAT sector and keeps stack use small.
const CHUNK: usize = 512;

/// SD SPI CRC7 (polynomial x^7 + x^3 + 1, shifted left with stop bit 1).
const fn sd_crc7(data: [u8; 5]) -> u8 {
    let mut crc = 0u8;
    let mut i = 0;
    while i < 5 {
        let mut d = data[i];
        let mut bit = 0;
        while bit < 8 {
            crc <<= 1;
            if ((d & 0x80) ^ (crc & 0x80)) != 0 {
                crc ^= 0x09;
            }
            d <<= 1;
            bit += 1;
        }
        i += 1;
    }
    (crc << 1) | 1
}

const CMD0_CRC: u8 = sd_crc7([0x40, 0, 0, 0, 0]);
const CMD13_CRC: u8 = sd_crc7([0x4D, 0, 0, 0, 0]);
const _: () = assert!(CMD0_CRC == 0x95);

pub type SharedSpi<'a> = RefCell<SpiDma<'a, Blocking>>;
type Device<'b, 'a> = RefCellDevice<'b, SpiDma<'a, Blocking>, Output<'a>, NoDelay>;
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
    /// A file with the destination name already exists.
    Exists,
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
    /// A card responds but has no readable FAT volume. The UI should offer to format it.
    Unreadable,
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
    unreadable: bool,
    capacity: u64,
}

impl<'b, 'a> SdService<'b, 'a> {
    pub fn new(bus: &'b SharedSpi<'a>, cs: Output<'a>) -> Result<Self, SdError> {
        let device = RefCellDevice::new_no_delay(bus, cs).map_err(|_| SdError::Busy)?;
        // Cap acquire retries: `AcquireOpts::default()` retries 50 times (~25 s of blocking
        // busy-wait if a card stops responding mid-init). Our fast CMD0 probe runs first, so
        // 2 retries is plenty for a real card without ever wedging the render loop.
        let card = SdCard::new_with_options(
            device,
            Delay::new(),
            AcquireOpts {
                use_crc: true,
                acquire_retries: 2,
            },
        );
        Ok(Self {
            bus,
            vmgr: Some(VolumeManager::new(card, FatClock)),
            mounted: false,
            unreadable: false,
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
                    self.unreadable = false;
                    SdEvent::Removed
                }
            }
        } else {
            match self.try_mount() {
                Ok(()) => {
                    self.unreadable = false;
                    SdEvent::Mounted
                }
                Err(SdError::Format) => {
                    self.drop_mount();
                    if self.unreadable {
                        SdEvent::NoChange
                    } else {
                        self.unreadable = true;
                        SdEvent::Unreadable
                    }
                }
                Err(_) => {
                    self.drop_mount();
                    if self.unreadable {
                        self.unreadable = false;
                        SdEvent::Removed
                    } else {
                        SdEvent::NoChange
                    }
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
        // Fast ~1 ms presence check before calling into `embedded-sdmmc` (whose `acquire()`
        // busy-waits ~500 ms per retry if no card is inserted).
        if !self.card_responds_to_cmd0()? {
            return Err(SdError::NoCard);
        }
        let vm = self.vmgr.as_mut().ok_or(SdError::Busy)?;
        // num_bytes() triggers card initialisation (CMD0/8/55/41, CID/CSD).
        let bytes = vm.device().num_bytes().map_err(|_| SdError::Card)?;
        // The card responded, so record its capacity even if the volume turns out unreadable.
        self.capacity = bytes;
        self.set_bus_hz(RUN_HZ)?;
        let vm = self.vmgr.as_mut().ok_or(SdError::Busy)?;
        let vol = fs(vm.open_raw_volume(VolumeIdx(0)))?;
        fs(vm.close_volume(vol))?;
        Ok(())
    }

    /// Clocks `bytes` of `0xFF` onto SPI2 with all CS lines HIGH (required by SD spec: >=74
    /// clocks before CMD0, and 8 trailing clocks after CS deasserts so the card releases MISO).
    fn clock_idle(&self, bytes: usize) -> Result<(), SdError> {
        let mut spi = self.bus.try_borrow_mut().map_err(|_| SdError::Busy)?;
        let ff = [0xFFu8; 10];
        let mut remaining = bytes;
        while remaining > 0 {
            let n = remaining.min(ff.len());
            spi.write(&ff[..n]).map_err(|_| SdError::Io)?;
            remaining -= n;
        }
        Ok(())
    }

    /// Fast (< 1.5 ms at 400 kHz) SD card presence probe: sends 80 idle clocks with CS high,
    /// then up to 2 `CMD0` commands and checks for `R1_IDLE_STATE` (`0x01`) within 16 bytes.
    /// Avoids calling `embedded-sdmmc`'s long blocking timeout loop when no card is inserted.
    fn card_responds_to_cmd0(&mut self) -> Result<bool, SdError> {
        self.clock_idle(10)?;
        let mut tx = [0xFFu8; 23];
        tx[1] = 0x40;
        tx[2] = 0x00;
        tx[3] = 0x00;
        tx[4] = 0x00;
        tx[5] = 0x00;
        tx[6] = CMD0_CRC;

        for _ in 0..2 {
            let mut rx = [0xFFu8; 23];
            let xfer = {
                let vm = self.vmgr.as_mut().ok_or(SdError::Busy)?;
                vm.device().spi(|dev| {
                    dev.transaction(&mut [Operation::Transfer(&mut rx, &tx)])
                        .map_err(|_| SdError::Io)
                })
            };
            let _ = self.clock_idle(1);
            xfer?;
            if let Some(&r1) = rx[7..].iter().find(|&&b| b != 0xFF) {
                if r1 == 0x01 {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Card capacity in bytes, as reported at the last successful mount.
    pub fn capacity_bytes(&self) -> u64 {
        self.capacity
    }

    /// Fast (< 0.1 ms at 20 MHz) `CMD13` (`SEND_STATUS`) health check for a mounted card.
    /// Detects hot-removal or a swapped uninitialised card without blocking for 500 ms inside
    /// `embedded-sdmmc`'s sector-read timeout.
    fn probe(&mut self) -> Result<(), SdError> {
        if !self.mounted {
            return Err(SdError::NoCard);
        }
        self.set_bus_hz(RUN_HZ)?;
        let mut tx = [0xFFu8; 23];
        tx[1] = 0x4D;
        tx[2] = 0x00;
        tx[3] = 0x00;
        tx[4] = 0x00;
        tx[5] = 0x00;
        tx[6] = CMD13_CRC;
        let mut rx = [0xFFu8; 23];
        let xfer = match self.vmgr.as_mut() {
            Some(vm) => vm.device().spi(|dev| {
                dev.transaction(&mut [Operation::Transfer(&mut rx, &tx)])
                    .map_err(|_| SdError::Io)
            }),
            None => Err(SdError::Busy),
        };
        let _ = self.clock_idle(1);
        let restored = self.restore_bus();
        xfer?;
        restored?;

        // While the 6-byte command is clocked in, a healthy SD card drives MISO high (`0xFF`).
        // Rejecting non-0xFF here catches a floating-low MISO line when no card is inserted.
        if rx[1..7].iter().any(|&b| b != 0xFF) {
            return Err(SdError::Card);
        }
        let resp = &rx[7..];
        let Some(pos) = resp.iter().position(|&b| b != 0xFF) else {
            return Err(SdError::Card);
        };
        if pos + 2 >= resp.len() {
            return Err(SdError::Card);
        }
        let r1 = resp[pos];
        let r2 = resp[pos + 1];
        let trailing = resp[pos + 2];
        if r1 == 0x00 && r2 == 0x00 && trailing == 0xFF {
            Ok(())
        } else {
            Err(SdError::Card)
        }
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

    /// Formats the inserted card as FAT32 (superfloppy, label `METIS`), then mounts it.
    ///
    /// Destructive: every file on the card is erased. Blocking for several seconds on a large
    /// card, so the caller should show a "Formatting" notice first.
    pub fn format_card(&mut self, serial: u32) -> Result<(), SdError> {
        self.drop_mount();
        self.set_bus_hz(INIT_HZ)?;
        if !self.card_responds_to_cmd0().unwrap_or(false) {
            let _ = self.restore_bus();
            return Err(SdError::Card);
        }
        let vm = self.vmgr.as_mut().ok_or(SdError::Busy)?;
        // num_bytes() triggers card initialisation, as in `mount_inner`.
        let bytes = match vm.device().num_bytes() {
            Ok(bytes) => bytes,
            Err(_) => {
                let _ = self.restore_bus();
                return Err(SdError::Card);
            }
        };
        self.set_bus_hz(RUN_HZ)?;
        let total_sectors = u32::try_from(bytes / u64::from(Block::LEN_U32)).map_err(|_| SdError::Full)?;
        let vm = self.vmgr.as_mut().ok_or(SdError::Busy)?;
        let mut sectors = CardSectors { device: vm.device() };
        let written = fat32::format_fat32(&mut sectors, total_sectors, "METIS", serial);
        let restored = self.restore_bus();
        written.map_err(|e| match e {
            fat32::FormatError::TooSmall { .. } => SdError::Format,
            fat32::FormatError::Write(_) => SdError::Io,
        })?;
        restored?;
        self.drop_mount();
        self.try_mount()
    }

    /// Renames a file by copying it to the new name and then deleting the original.
    ///
    /// FAT has no atomic rename in `embedded-sdmmc`, so a power cut mid-copy can leave both
    /// files. The destination is never overwritten.
    pub fn rename_file(&mut self, from: &str, to: &str) -> Result<(), SdError> {
        if from == to {
            return Ok(());
        }
        let (from_dirs, from_name) = split_path(from)?;
        let (to_dirs, to_name) = split_path(to)?;
        self.run(|vm| {
            let vol = fs(vm.open_raw_volume(VolumeIdx(0)))?;
            let result = copy_then_remove(vm, vol, &from_dirs, from_name, &to_dirs, to_name);
            let _ = vm.close_volume(vol);
            result
        })
    }

    fn set_bus_hz(&self, hz: u32) -> Result<(), SdError> {
        let mut spi = self.bus.try_borrow_mut().map_err(|_| SdError::Busy)?;
        spi.apply_config(&SpiConfig::default().with_frequency(Rate::from_hz(hz)))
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
        SdError::Busy | SdError::Io | SdError::Format | SdError::Fs | SdError::Exists => {
            StoreError::Io
        }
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

/// Streams `CardSectors` writes into the SD card. Multi-block writes keep formatting fast.
struct CardSectors<'x, 'b, 'a> {
    device: &'x mut Card<'b, 'a>,
}

impl SectorWriter for CardSectors<'_, '_, '_> {
    type Error = ();

    fn write_sector(&mut self, lba: u32, sector: &[u8; fat32::SECTOR]) -> Result<(), ()> {
        let block = Block { contents: *sector };
        BlockDevice::write(&*self.device, core::slice::from_ref(&block), BlockIdx(lba)).map_err(|_| ())
    }

    fn write_zeros(&mut self, lba: u32, count: u32) -> Result<(), ()> {
        // Eight blocks (4 KiB) per multi-block command keeps the stack buffer small.
        const BATCH: u32 = 8;
        let zero: [Block; BATCH as usize] = core::array::from_fn(|_| Block::new());
        let mut done = 0u32;
        while done < count {
            // Formatting a large card zeroes megabytes of FAT in one render-loop pass.
            crate::crash::feed_watchdog();
            let n = (count - done).min(BATCH);
            BlockDevice::write(&*self.device, &zero[..n as usize], BlockIdx(lba + done)).map_err(|_| ())?;
            done += n;
        }
        Ok(())
    }
}

/// Copies `from` to `to` (creating `to`'s folders, never overwriting), then deletes `from`.
fn copy_then_remove<'b, 'a>(
    vm: &mut Vmgr<'b, 'a>,
    vol: RawVolume,
    from_dirs: &[&str],
    from_name: &str,
    to_dirs: &[&str],
    to_name: &str,
) -> Result<(), SdError> {
    ensure_dirs(vm, vol, to_dirs)?;
    let exists = with_dir(vm, vol, to_dirs, |vm, dir| {
        match vm.open_file_in_dir(dir, to_name, Mode::ReadOnly) {
            Ok(file) => {
                let _ = vm.close_file(file);
                Ok(true)
            }
            Err(FsError::NotFound) => Ok(false),
            Err(e) => Err(map_fs(e)),
        }
    })?;
    if exists {
        return Err(SdError::Exists);
    }
    with_dir(vm, vol, from_dirs, |vm, from_dir| {
        let src = fs(vm.open_file_in_dir(from_dir, from_name, Mode::ReadOnly))?;
        let copied = with_dir(vm, vol, to_dirs, |vm, to_dir| {
            let dst = fs(vm.open_file_in_dir(to_dir, to_name, Mode::ReadWriteCreateOrTruncate))?;
            let streamed = copy_stream(vm, src, dst);
            let closed = fs(vm.close_file(dst));
            if streamed.is_err() || closed.is_err() {
                // Do not leave a truncated copy behind next to the original.
                let _ = vm.delete_file_in_dir(to_dir, to_name);
            }
            streamed.and(closed)
        });
        let _ = vm.close_file(src);
        copied
    })?;
    with_dir(vm, vol, from_dirs, |vm, from_dir| {
        fs(vm.delete_file_in_dir(from_dir, from_name))
    })
}

fn copy_stream<'b, 'a>(vm: &mut Vmgr<'b, 'a>, src: RawFile, dst: RawFile) -> Result<(), SdError> {
    let mut chunk = [0u8; CHUNK];
    loop {
        let n = fs(vm.read(src, &mut chunk))?;
        if n == 0 {
            break;
        }
        fs(vm.write(dst, &chunk[..n]))?;
    }
    fs(vm.flush_file(dst))
}
