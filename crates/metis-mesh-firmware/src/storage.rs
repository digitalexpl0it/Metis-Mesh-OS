//! Internal-flash persistence (the `kv` and `otadata` partitions, see `partitions.csv`).
//!
//! Small, precious state lives here: user settings, the firmware install boot record, and the
//! OTA slot table the bootloader reads. The bulk data (chat history, battery log, backups)
//! lives on the microSD card instead.

use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};
use esp_println::println;
use esp_storage::{FlashStorage, FlashStorageError};
use metis_mesh_core::flash_kv::{DualSlot, FlashIo, KvError};
use metis_mesh_core::ota::{
    encode_entry, parse_entry, select_boot, BootChoice, BootRecord, BootRecordError, OtaEntry,
    OTA_ENTRY_LEN,
};
use metis_mesh_core::settings::{Settings, SettingsError};

/// Absolute flash offset of the `kv` partition. Must match `partitions.csv`.
pub const KV_OFFSET: u32 = 0x10000;
/// Size of the `kv` partition. Must match `partitions.csv`.
pub const KV_SIZE: u32 = 0x40000;

/// Settings occupy the first ping-pong pair.
const SETTINGS_SLOT: DualSlot = DualSlot::new(KV_OFFSET);
/// Firmware install boot record (pending trial, attempts, notice). Second pair in `kv`.
const BOOT_RECORD_SLOT: DualSlot = DualSlot::new(KV_OFFSET + 2 * FlashStorage::SECTOR_SIZE);

/// Absolute offset of the `otadata` partition (two 4 KiB sectors). Must match `partitions.csv`.
pub const OTADATA_OFFSET: u32 = 0x9000;
/// Sector size of otadata. Entry `n` is the first 32 bytes of sector `n`.
pub const OTADATA_SECTOR: u32 = 0x1000;
/// Absolute offsets of the two app slots. Must match `partitions.csv`.
pub const OTA_SLOT_OFFSETS: [u32; 2] = [0x60000, 0x560000];

// The settings pair and the boot-record pair must both fit inside the kv partition, and the
// otadata partition must start on a sector boundary.
const _: () = assert!(KV_SIZE >= 4 * FlashStorage::SECTOR_SIZE);
const _: () = assert!(OTADATA_OFFSET % FlashStorage::SECTOR_SIZE == 0);

/// Adapts `esp-storage` (absolute offsets, 4-byte writes, 4 KiB erase) to [`FlashIo`].
pub struct InternalFlash {
    flash: FlashStorage,
}

impl InternalFlash {
    pub fn new() -> Self {
        Self {
            flash: FlashStorage::new(),
        }
    }
}

impl FlashIo for InternalFlash {
    type Error = FlashStorageError;

    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        ReadNorFlash::read(&mut self.flash, offset, buf)
    }

    fn erase_sector(&mut self, offset: u32) -> Result<(), Self::Error> {
        NorFlash::erase(&mut self.flash, offset, offset + FlashStorage::SECTOR_SIZE)
    }

    fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error> {
        NorFlash::write(&mut self.flash, offset, data)
    }
}

/// Outcome of loading settings at boot, so the boot log can say what happened.
#[derive(Debug)]
pub enum SettingsLoad {
    /// Stored settings were read and applied.
    Loaded(Settings),
    /// Nothing stored yet (first boot). Defaults are used and nothing is written until
    /// the user changes a setting.
    FirstBoot(Settings),
    /// The stored record was corrupt or unreadable. Defaults are used and written back
    /// immediately so the bad record is replaced.
    Recovered(Settings),
    /// The stored record came from a newer image. Defaults are used for this session and
    /// the record is left untouched, so the newer image still finds its own settings.
    NewerImage { version: u8, settings: Settings },
}

impl SettingsLoad {
    pub fn into_settings(self) -> Settings {
        match self {
            SettingsLoad::Loaded(s)
            | SettingsLoad::FirstBoot(s)
            | SettingsLoad::Recovered(s)
            | SettingsLoad::NewerImage { settings: s, .. } => s,
        }
    }
}

/// Reads settings from internal flash. Never fails: problems fall back to defaults.
pub fn load_settings(kv: &mut InternalFlash) -> SettingsLoad {
    match SETTINGS_SLOT.load(kv) {
        Ok(Some(bytes)) => match Settings::decode(&bytes) {
            Ok(s) => SettingsLoad::Loaded(s),
            Err(SettingsError::TooNew(version)) => SettingsLoad::NewerImage {
                version,
                settings: Settings::default(),
            },
            Err(e) => {
                println!("settings: stored record rejected ({e:?}); restoring defaults");
                SettingsLoad::Recovered(Settings::default())
            }
        },
        Ok(None) => SettingsLoad::FirstBoot(Settings::default()),
        Err(e) => {
            println!("settings: flash read failed ({e:?}); restoring defaults");
            SettingsLoad::Recovered(Settings::default())
        }
    }
}

/// Writes settings to internal flash. Errors are logged and returned for the caller to
/// surface (for example, as a "Save failed" toast). A failed save never corrupts the
/// previously stored value.
pub fn save_settings(
    kv: &mut InternalFlash,
    settings: &Settings,
) -> Result<(), KvError<FlashStorageError>> {
    let bytes = settings.encode();
    let result = SETTINGS_SLOT.save(kv, &bytes);
    if let Err(ref e) = result {
        println!("settings: save failed ({e:?})");
    }
    result.map(|_seq| ())
}

// ---------------------------------------------------------------------------------------------
// OTA slot table (otadata) and install boot record
// ---------------------------------------------------------------------------------------------

/// Reads both otadata entries and returns what the bootloader will run.
pub fn read_boot_choice(flash: &mut InternalFlash) -> Result<BootChoice, FlashStorageError> {
    let first = read_otadata_entry(flash, 0)?;
    let second = read_otadata_entry(flash, 1)?;
    Ok(select_boot(&[first, second]))
}

fn read_otadata_entry(
    flash: &mut InternalFlash,
    sector: u8,
) -> Result<Option<OtaEntry>, FlashStorageError> {
    let mut raw = [0u8; OTA_ENTRY_LEN];
    flash.read(OTADATA_OFFSET + u32::from(sector) * OTADATA_SECTOR, &mut raw)?;
    Ok(parse_entry(&raw))
}

/// Writes an otadata entry into `sector` by erasing the sector and programming the entry.
/// Callers never pick the sector that holds the current choice (see
/// `ota::sector_for_new_entry`), so an interrupted write leaves the old choice bootable.
pub fn write_otadata_entry(
    flash: &mut InternalFlash,
    sector: u8,
    entry: &OtaEntry,
) -> Result<(), FlashStorageError> {
    let base = OTADATA_OFFSET + u32::from(sector) * OTADATA_SECTOR;
    flash.erase_sector(base)?;
    flash.write(base, &encode_entry(entry))
}

/// What the install boot record looked like at boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootRecordLoad {
    /// Nothing stored (or only a damaged copy, which is replaced on the next save).
    Absent,
    Loaded(BootRecord),
    /// Flash could not be read, or the record came from a newer image. Installs are blocked and
    /// the record is left alone.
    Unreadable,
}

pub fn load_boot_record(flash: &mut InternalFlash) -> BootRecordLoad {
    match BOOT_RECORD_SLOT.load(flash) {
        Ok(None) => BootRecordLoad::Absent,
        Ok(Some(bytes)) => match BootRecord::decode(&bytes) {
            Ok(record) => BootRecordLoad::Loaded(record),
            Err(BootRecordError::TooNew(version)) => {
                println!("ota: boot record is from image v{version}; leaving it alone");
                BootRecordLoad::Unreadable
            }
            Err(e) => {
                println!("ota: boot record rejected ({e:?}); treating as absent");
                BootRecordLoad::Absent
            }
        },
        Err(e) => {
            println!("ota: boot record read failed ({e:?})");
            BootRecordLoad::Unreadable
        }
    }
}

pub fn save_boot_record(
    flash: &mut InternalFlash,
    record: &BootRecord,
) -> Result<(), KvError<FlashStorageError>> {
    BOOT_RECORD_SLOT.save(flash, &record.encode()).map(|_seq| ())
}
