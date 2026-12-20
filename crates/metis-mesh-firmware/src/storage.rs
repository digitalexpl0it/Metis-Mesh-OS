//! Internal-flash persistence (the `kv` and `otadata` partitions, see `partitions.csv`).
//!
//! Small, precious state lives here: user settings, the firmware install boot record, the OTA
//! slot table the bootloader reads, and the marker that the internal LittleFS volume was
//! formatted by this firmware. Bulk data (chat history, battery log, backups) lives in the
//! `storage` partition, either the internal volume (`flash_fs`) or the microSD card.

use alloc::vec::Vec;
use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};
use esp_println::println;
use esp_storage::{FlashStorage, FlashStorageError};
use metis_mesh_core::flash_blob::{BlobError, BlobInfo, FlashBlob};
use metis_mesh_core::flash_kv::{DualSlot, FlashIo, KvError};
use metis_mesh_core::flash_log::FlashRingLog;
use metis_mesh_core::identity::{IdentityError, NodeIdentity};
use metis_mesh_core::ota::{
    encode_entry, parse_entry, select_boot, BootChoice, BootRecord, BootRecordError, OtaEntry,
    OTA_ENTRY_LEN,
};
use metis_mesh_core::records::{
    decode_stored_channels, decode_stored_contact, decode_stored_message, encode_stored_channels,
    encode_stored_contact, encode_stored_message, StoredChannel, StoredContact, StoredMessage,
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
/// Persistent Ed25519 node identity keypair. Third pair in `kv`.
const IDENTITY_SLOT: DualSlot = DualSlot::new(KV_OFFSET + 4 * FlashStorage::SECTOR_SIZE);
/// Persistent user-joined channels (`#hashtag` + Private AES-128). Fourth pair in `kv`.
const CHANNELS_SLOT: DualSlot = DualSlot::new(KV_OFFSET + 6 * FlashStorage::SECTOR_SIZE);
/// Marker that the internal LittleFS volume was formatted by this firmware. Written after a
/// successful format. With it present, a volume that stops mounting is reported as corrupt
/// instead of being silently reformatted (see `lfs_volume` module docs). Fifth pair in `kv`.
const FS_MARKER_SLOT: DualSlot = DualSlot::new(KV_OFFSET + 8 * FlashStorage::SECTOR_SIZE);
/// BLE bond table (`metis_mesh_core::bonds` blob), sectors 10-11.
const BLE_BONDS_SLOT: DualSlot = DualSlot::new(KV_OFFSET + 10 * FlashStorage::SECTOR_SIZE);
/// Claimed admin-password table (`metis_mesh_core::claim_store` blob), sectors 12-13.
const CLAIMS_SLOT: DualSlot = DualSlot::new(KV_OFFSET + 12 * FlashStorage::SECTOR_SIZE);
/// Last trusted wall-clock Unix seconds (survives hard power-off; RTC fast does not).
/// Sectors 14-15.
const WALL_CLOCK_SLOT: DualSlot = DualSlot::new(KV_OFFSET + 14 * FlashStorage::SECTOR_SIZE);
/// Payload stored in [`FS_MARKER_SLOT`]. Only its presence matters.
const FS_MARKER_PAYLOAD: &[u8] = b"LFS1";
/// Payload magic for [`WALL_CLOCK_SLOT`]: `MTCK` + u32 LE unix seconds.
const WALL_CLOCK_MAGIC: [u8; 4] = *b"MTCK";
/// Same floor as `clock::MIN_VALID_UNIX` (Nov 2023) — keep in sync.
const WALL_CLOCK_MIN_UNIX: u32 = 1_700_000_000;

/// Absolute offset of the `otadata` partition (two 4 KiB sectors). Must match `partitions.csv`.
pub const OTADATA_OFFSET: u32 = 0x9000;
/// Sector size of otadata. Entry `n` is the first 32 bytes of sector `n`.
pub const OTADATA_SECTOR: u32 = 0x1000;
/// Absolute offsets of the two app slots. Must match `partitions.csv`.
pub const OTA_SLOT_OFFSETS: [u32; 2] = [0x60000, 0x560000];

/// Physical flash offset of the app partition the CPU is executing from (ESP32-S3 MMU).
///
/// Used to detect bootloader fallback: otadata may select `ota_1` while the running image
/// is still `ota_0` (silent Wi-Fi OTA failure mode).
pub fn booted_ota_slot() -> Option<u8> {
    // Same MMU probe as `esp_bootloader_esp_idf::partitions::PartitionTable::booted_partition`
    // for ESP32-S3: entry 0 physical address, 64 KiB granularity.
    let paddr = unsafe { ((0x600C_5000 as *const u32).read_volatile() & 0xff) << 16 };
    if paddr == OTA_SLOT_OFFSETS[0] {
        Some(0)
    } else if paddr == OTA_SLOT_OFFSETS[1] {
        Some(1)
    } else {
        None
    }
}

// Settings, boot-record, identity, channels, FS marker, BLE bonds, claims, and wall-clock
// pairs (sectors 0..15) must fit inside kv. otadata must be sector-aligned.
const _: () = assert!(KV_SIZE >= 16 * FlashStorage::SECTOR_SIZE);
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
        // Blob saves (e.g. the 1 MiB emoji pack) erase hundreds of sectors in one call.
        crate::crash::feed_watchdog();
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

/// True when the internal volume was formatted by this firmware before. A read error counts as
/// present, so an unreadable marker can never cause a reformat.
pub fn fs_marker_present(kv: &mut InternalFlash) -> bool {
    match FS_MARKER_SLOT.load(kv) {
        Ok(found) => found.is_some(),
        Err(e) => {
            println!("storage: fs marker read failed ({e:?}); treating volume as formatted");
            true
        }
    }
}

/// Records that the internal volume has been formatted. A failed write is logged; the next boot
/// then sees a valid volume without a marker and records it again.
pub fn set_fs_marker(kv: &mut InternalFlash) {
    if let Err(e) = FS_MARKER_SLOT.save(kv, FS_MARKER_PAYLOAD) {
        println!("storage: fs marker save failed ({e:?})");
    }
}

/// Last GPS/mesh-synced Unix time written before power-off. Used when RTC fast RAM was wiped.
pub fn load_wall_clock_unix(kv: &mut InternalFlash) -> Option<u32> {
    match WALL_CLOCK_SLOT.load(kv) {
        Ok(Some(bytes)) if bytes.len() >= 8 && bytes[..4] == WALL_CLOCK_MAGIC => {
            let unix = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            if unix >= WALL_CLOCK_MIN_UNIX {
                Some(unix)
            } else {
                None
            }
        }
        Ok(_) => None,
        Err(e) => {
            println!("storage: wall clock load failed ({e:?})");
            None
        }
    }
}

/// Persists a trusted wall-clock Unix time across hard power cycles (DualSlot, power-cut safe).
pub fn save_wall_clock_unix(
    kv: &mut InternalFlash,
    unix: u32,
) -> Result<(), KvError<FlashStorageError>> {
    if unix < WALL_CLOCK_MIN_UNIX {
        return Ok(());
    }
    let mut payload = [0u8; 8];
    payload[..4].copy_from_slice(&WALL_CLOCK_MAGIC);
    payload[4..].copy_from_slice(&unix.to_le_bytes());
    let result = WALL_CLOCK_SLOT.save(kv, &payload);
    if let Err(ref e) = result {
        println!("storage: wall clock save failed ({e:?})");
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

/// Loads the node's persistent Ed25519 identity from internal flash, or returns `None` on
/// first boot / damaged record so the caller can generate and save a fresh one.
pub fn load_identity(flash: &mut InternalFlash) -> Option<NodeIdentity> {
    match IDENTITY_SLOT.load(flash) {
        Ok(Some(bytes)) => match NodeIdentity::decode(&bytes) {
            Ok(id) => Some(id),
            Err(IdentityError::TooNew(v)) => {
                println!("identity: record from newer image v{v}");
                None
            }
            Err(e) => {
                println!("identity: stored record rejected ({e:?}), regenerating");
                None
            }
        },
        Ok(None) => None,
        Err(e) => {
            println!("identity: flash read failed ({e:?})");
            None
        }
    }
}

/// Loads the persisted BLE bond blob. Returns an empty blob on first boot or damaged storage, so
/// the phone simply pairs again instead of the node refusing to start Bluetooth.
pub fn load_ble_bonds(flash: &mut InternalFlash) -> Vec<u8> {
    match BLE_BONDS_SLOT.load(flash) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => Vec::new(),
        Err(e) => {
            println!("ble bonds: flash read failed ({e:?}), pairing starts empty");
            Vec::new()
        }
    }
}

/// Saves the BLE bond blob (CRC-checked dual-slot write, power-cut safe).
pub fn save_ble_bonds(
    flash: &mut InternalFlash,
    blob: &[u8],
) -> Result<(), KvError<FlashStorageError>> {
    BLE_BONDS_SLOT.save(flash, blob).map(|_seq| ())
}

/// Loads the encrypted admin-claim blob. Empty on first boot or damaged storage.
pub fn load_claims(flash: &mut InternalFlash) -> Vec<u8> {
    match CLAIMS_SLOT.load(flash) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => Vec::new(),
        Err(e) => {
            println!("claims: flash read failed ({e:?}), starting empty");
            Vec::new()
        }
    }
}

/// Saves the encrypted admin-claim blob (CRC-checked dual-slot write).
pub fn save_claims(
    flash: &mut InternalFlash,
    blob: &[u8],
) -> Result<(), KvError<FlashStorageError>> {
    CLAIMS_SLOT.save(flash, blob).map(|_seq| ())
}

pub fn save_identity(
    flash: &mut InternalFlash,
    id: &NodeIdentity,
) -> Result<(), KvError<FlashStorageError>> {
    IDENTITY_SLOT.save(flash, &id.encode()).map(|_seq| ())
}

/// Loads saved user channels (`#hashtag` and Private) from internal flash (`kv` partition).
pub fn load_channels(flash: &mut InternalFlash) -> Vec<StoredChannel> {
    match CHANNELS_SLOT.load(flash) {
        Ok(Some(bytes)) => match decode_stored_channels(&bytes) {
            Ok(list) => list,
            Err(e) => {
                println!("channels: stored record rejected ({e:?}), starting empty");
                Vec::new()
            }
        },
        Ok(None) => Vec::new(),
        Err(e) => {
            println!("channels: flash read failed ({e:?})");
            Vec::new()
        }
    }
}

/// Persists user-joined channels to internal flash (`kv` partition, CRC + ping-pong safe).
pub fn save_channels(
    flash: &mut InternalFlash,
    channels: &[StoredChannel],
) -> Result<(), KvError<FlashStorageError>> {
    CHANNELS_SLOT
        .save(flash, &encode_stored_channels(channels))
        .map(|_seq| ())
}

// ---------------------------------------------------------------------------------------------
// Internal `storage` partition (0xA60000, 5.625 MiB): wear-leveled message & contact ring logs
// ---------------------------------------------------------------------------------------------

/// Absolute flash offset of the `storage` partition. Must match `partitions.csv`.
pub const STORAGE_OFFSET: u32 = 0xA60000;
/// Size of the `storage` partition (5.625 MiB = 1440 sectors). Must match `partitions.csv`.
pub const STORAGE_SIZE: u32 = 0x5A0000;

/// Messages ring: 64 × 4 KiB = 256 KiB (~2,000+ chat messages, 64× wear leveling).
pub const MSG_LOG_SECTORS: u32 = 64;
const MSG_LOG_OFFSET: u32 = STORAGE_OFFSET;

/// Contacts ring: 32 × 4 KiB = 128 KiB (append-only upserts + tombstones + look-ahead GC).
pub const CONTACT_LOG_SECTORS: u32 = 32;
const CONTACT_LOG_OFFSET: u32 = MSG_LOG_OFFSET + MSG_LOG_SECTORS * FlashStorage::SECTOR_SIZE;

/// Cached `emoji.pack` blob: 288 × 4 KiB = 1,152 KiB (1.125 MiB, CRC32 + power-cut safe;
/// fits the full 1,058,066-byte WADAMESH `emoji.pack` with ~94 KiB margin and loads into
/// PSRAM at boot so full-color emojis work with no microSD card inserted).
pub const EMOJI_PACK_SECTORS: u32 = 288;
const EMOJI_PACK_OFFSET: u32 = CONTACT_LOG_OFFSET + CONTACT_LOG_SECTORS * FlashStorage::SECTOR_SIZE;
const EMOJI_PACK_BLOB: FlashBlob = FlashBlob::new(EMOJI_PACK_OFFSET, EMOJI_PACK_SECTORS);

/// Remaining 1,056 × 4 KiB = 4.125 MiB free in the `storage` partition for the internal
/// LittleFS volume (offline map tiles remain microSD-only).
pub const FREE_STORAGE_SECTORS: u32 = 1056;

/// Absolute offset of the LittleFS volume (browsable `/flash` files). It occupies the whole
/// free region after the emoji blob, so it starts at `0xBE0000` and ends at the partition end.
pub const FS_OFFSET: u32 = EMOJI_PACK_OFFSET + EMOJI_PACK_SECTORS * FlashStorage::SECTOR_SIZE;
/// Number of 4 KiB blocks in the LittleFS volume.
pub const FS_SECTORS: u32 = FREE_STORAGE_SECTORS;

const _: () = assert!(FS_OFFSET + FS_SECTORS * FlashStorage::SECTOR_SIZE == STORAGE_OFFSET + STORAGE_SIZE);

const _: () = assert!(
    (MSG_LOG_SECTORS + CONTACT_LOG_SECTORS + EMOJI_PACK_SECTORS + FREE_STORAGE_SECTORS)
        * FlashStorage::SECTOR_SIZE
        == STORAGE_SIZE
);

/// Reads only the 16-byte header of the internal-flash `emoji.pack` cache (fast).
pub fn peek_emoji_pack_flash(flash: &mut InternalFlash) -> Option<BlobInfo> {
    match EMOJI_PACK_BLOB.peek_info(flash) {
        Ok(info) => info,
        Err(e) => {
            println!("storage: emoji.pack peek failed ({e:?})");
            None
        }
    }
}

/// Loads and CRC32-verifies the cached `emoji.pack` from internal flash into PSRAM.
pub fn load_emoji_pack_flash(flash: &mut InternalFlash) -> Option<Vec<u8>> {
    match EMOJI_PACK_BLOB.load(flash) {
        Ok(bytes) => bytes,
        Err(e) => {
            println!("storage: emoji.pack load failed ({e:?})");
            None
        }
    }
}

/// Caches a validated `emoji.pack` into internal flash so it survives SD removal & reboots.
pub fn save_emoji_pack_flash(
    flash: &mut InternalFlash,
    raw: &[u8],
) -> Result<BlobInfo, BlobError<FlashStorageError>> {
    let res = EMOJI_PACK_BLOB.save(flash, raw);
    if let Err(ref e) = res {
        println!("storage: emoji.pack cache save failed ({e:?})");
    }
    res
}

/// Invalidates the cached `emoji.pack` blob (Market Remove / factory-style clear).
pub fn clear_emoji_pack_flash(
    flash: &mut InternalFlash,
) -> Result<(), BlobError<FlashStorageError>> {
    let res = EMOJI_PACK_BLOB.clear(flash);
    if let Err(ref e) = res {
        println!("storage: emoji.pack clear failed ({e:?})");
    }
    res
}

/// Power-cut-safe, wear-leveled chat message store backed by internal NOR flash.
pub struct MessageStore {
    log: FlashRingLog,
}

impl MessageStore {
    pub const fn new() -> Self {
        Self {
            log: FlashRingLog::new(MSG_LOG_OFFSET, MSG_LOG_SECTORS),
        }
    }

    /// Scans internal flash at boot and returns up to the newest `max_keep` messages in
    /// chronological order (oldest first). Never panics: corrupt records are skipped.
    pub fn load(&mut self, flash: &mut InternalFlash, max_keep: usize) -> Vec<StoredMessage> {
        let mut msgs: Vec<StoredMessage> = Vec::new();
        match self.log.scan(flash, |_sec, payload| {
            if let Ok(m) = decode_stored_message(payload) {
                if max_keep > 0 && msgs.len() >= max_keep {
                    msgs.remove(0);
                }
                msgs.push(m);
            }
        }) {
            Ok(report) => {
                println!(
                    "storage: restored {} messages ({} total records across {} sectors, {} torn)",
                    msgs.len(),
                    report.records,
                    report.valid_sectors,
                    report.torn_sectors
                );
            }
            Err(e) => {
                println!("storage: message ring scan failed ({e:?}); starting empty");
                msgs.clear();
            }
        }
        msgs
    }

    /// Appends one message durably to internal flash (single 4-byte-aligned write in place;
    /// erases a sector only once every ~35 messages).
    pub fn append(
        &mut self,
        flash: &mut InternalFlash,
        msg: &StoredMessage,
    ) -> Result<(), KvError<FlashStorageError>> {
        let encoded = encode_stored_message(msg);
        let res = self.log.append(flash, &encoded);
        if let Err(ref e) = res {
            println!("storage: message append failed ({e:?})");
        }
        res.map(|_| ())
    }

    /// Erases all persisted messages in internal flash.
    pub fn clear(
        &mut self,
        flash: &mut InternalFlash,
    ) -> Result<(), KvError<FlashStorageError>> {
        let res = self.log.clear(flash);
        if let Err(ref e) = res {
            println!("storage: message ring clear failed ({e:?})");
        }
        res
    }
}

/// Power-cut-safe, wear-leveled contact store backed by internal NOR flash.
///
/// Tracks which flash sector holds the newest record for each live contact so that before
/// wrap-around ever erases a sector, every live contact in the next victim sector is safely
/// copied forward into the freshly opened sector first. Favorites and long-unheard saved
/// contacts are never evicted by noisy repeater adverts.
pub struct ContactStore {
    log: FlashRingLog,
    live: Vec<(StoredContact, u32)>,
}

impl ContactStore {
    pub const fn new() -> Self {
        Self {
            log: FlashRingLog::new(CONTACT_LOG_OFFSET, CONTACT_LOG_SECTORS),
            live: Vec::new(),
        }
    }

    /// Exact match, or prefix-only placeholder upgrading to a full key.
    /// Never treats two distinct full keys that share `[..8]` as the same.
    fn same_key(a: &[u8; 32], b: &[u8; 32]) -> bool {
        metis_mesh_core::contact_keys::keys_match_storage(a, b)
    }

    /// True for fallback labels like `Node-AD412ECC` (no real name heard yet).
    /// A placeholder must never overwrite a known real name in the store:
    /// boot once persisted a materialized claimed placeholder and the
    /// latest-wins ring replay then reverted a learned repeater name on
    /// every reboot.
    fn is_placeholder_name(name: &str) -> bool {
        metis_mesh_core::contact_keys::is_placeholder_node_name(name)
    }

    /// Restore priority: claimed contacts always win a window slot, then
    /// favorites, then saved, then plain heard nodes.
    fn priority(c: &StoredContact) -> u8 {
        if c.claimed {
            3
        } else if c.favorite {
            2
        } else if c.saved {
            1
        } else {
            0
        }
    }

    /// Returns `incoming` with its identity protected: a placeholder (or
    /// empty) label never downgrades a real name already known for the same
    /// key, and a placeholder-named record never clears the sticky
    /// claimed/favorite/saved bits either. Placeholder records were written
    /// into the ring by older firmware at every boot; without this, replaying
    /// one after the real record silently un-favorited the contact even
    /// though its name survived. Genuine un-favorite/unclaim writes always
    /// carry the contact's real name, so latest-wins still applies to them.
    fn protect_name(existing: &StoredContact, mut incoming: StoredContact) -> StoredContact {
        if !existing.name.is_empty()
            && !Self::is_placeholder_name(&existing.name)
            && (incoming.name.is_empty() || Self::is_placeholder_name(&incoming.name))
        {
            incoming.name = existing.name.clone();
            incoming.claimed |= existing.claimed;
            incoming.favorite |= existing.favorite;
            incoming.saved |= existing.saved;
        }
        incoming
    }

    /// Replays the contact ring oldest-to-newest, applying upserts and delete tombstones,
    /// and returns up to `max_contacts` live contacts.
    #[inline(never)]
    pub fn load(&mut self, flash: &mut InternalFlash, max_contacts: usize) -> Vec<StoredContact> {
        self.live.clear();
        match self.log.scan(flash, |sec, payload| {
            if let Ok(c) = decode_stored_contact(payload) {
                if c.deleted {
                    // Tombstones match exact or prefix so upgraded keys clear the old row.
                    self.live
                        .retain(|(k, _)| !Self::same_key(&k.public_key, &c.public_key));
                } else if let Some(slot) = self
                    .live
                    .iter_mut()
                    .find(|(k, _)| Self::same_key(&k.public_key, &c.public_key))
                {
                    let merged = Self::protect_name(&slot.0, c);
                    *slot = (merged, sec);
                } else if self.live.len() < max_contacts {
                    self.live.push((c, sec));
                } else {
                    // Window full: a higher-priority contact (claimed >
                    // favorite > saved > plain heard) displaces the stalest
                    // lowest-priority row instead of vanishing until the next
                    // boot. `saved` must NOT protect a row here — every
                    // auto-heard advert is written with `saved: true`, so a
                    // `!saved` victim search never finds one and claimed /
                    // favorited repeaters fell out of the restore window on
                    // every reboot once 128 distinct nodes had been heard.
                    let incoming_prio = Self::priority(&c);
                    let victim = self
                        .live
                        .iter()
                        .enumerate()
                        .filter(|(_, (k, _))| Self::priority(k) < incoming_prio)
                        .min_by_key(|(_, (k, _))| (Self::priority(k), k.last_seen_ts))
                        .map(|(i, _)| i);
                    if let Some(pos) = victim {
                        self.live[pos] = (c, sec);
                    }
                }
            }
        }) {
            Ok(report) => {
                let claimed = self.live.iter().filter(|(c, _)| c.claimed).count();
                let favorites = self.live.iter().filter(|(c, _)| c.favorite).count();
                println!(
                    "storage: restored {} contacts ({claimed} claimed, {favorites} favorite; {} log records across {} sectors, {} torn)",
                    self.live.len(),
                    report.records,
                    report.valid_sectors,
                    report.torn_sectors
                );
            }
            Err(e) => {
                println!("storage: contact ring scan failed ({e:?}); starting empty");
                self.live.clear();
            }
        }
        self.live.iter().map(|(c, _)| c.clone()).collect()
    }

    /// Rotates if needed and performs power-cut-safe look-ahead migration of any live
    /// contacts residing in the sector that would be erased on the *next* rotation.
    fn prepare_for_write(
        &mut self,
        flash: &mut InternalFlash,
        payload_len: usize,
    ) -> Result<(), KvError<FlashStorageError>> {
        if self.log.will_rotate(payload_len) {
            let (_new_sec, lookahead_victim) = self.log.rotate_sector(flash)?;
            // Copy every live contact still anchored in `lookahead_victim` into `new_sec`.
            // Since all of them originally fit in one 4 KiB sector, they fit in `new_sec`
            // without touching `lookahead_victim`.
            for (contact, sector) in self.live.iter_mut() {
                if *sector == lookahead_victim {
                    let bytes = encode_stored_contact(contact);
                    let moved_to = self.log.append_in_place(flash, &bytes)?;
                    *sector = moved_to;
                }
            }
        }
        Ok(())
    }

    /// Durably upserts a contact (keyed by 32-byte Ed25519 public key).
    #[inline(never)]
    pub fn upsert(
        &mut self,
        flash: &mut InternalFlash,
        contact: &StoredContact,
    ) -> Result<(), KvError<FlashStorageError>> {
        // Never let a placeholder label downgrade a known real name, in the
        // appended record or the live set.
        let protected;
        let contact = if let Some((existing, _)) = self
            .live
            .iter()
            .find(|(k, _)| Self::same_key(&k.public_key, &contact.public_key))
        {
            protected = Self::protect_name(existing, contact.clone());
            &protected
        } else {
            contact
        };
        let encoded = encode_stored_contact(contact);
        self.prepare_for_write(flash, encoded.len())?;
        let sec = self.log.append(flash, &encoded)?;
        if let Some(slot) = self
            .live
            .iter_mut()
            .find(|(k, _)| Self::same_key(&k.public_key, &contact.public_key))
        {
            *slot = (contact.clone(), sec);
        } else {
            self.live.push((contact.clone(), sec));
        }
        Ok(())
    }

    /// Durably deletes a contact by appending a power-cut-safe tombstone record.
    pub fn delete(
        &mut self,
        flash: &mut InternalFlash,
        public_key: [u8; 32],
    ) -> Result<(), KvError<FlashStorageError>> {
        let tombstone = StoredContact {
            public_key,
            name: alloc::string::String::new(),
            role: 0,
            favorite: false,
            saved: false,
            claimed: false,
            deleted: true,
            rssi_dbm: 0,
            snr_x10: 0,
            hops: 0,
            last_seen_ts: 0,
            location_e6: None,
        };
        let encoded = encode_stored_contact(&tombstone);
        self.prepare_for_write(flash, encoded.len())?;
        self.log.append(flash, &encoded)?;
        self.live
            .retain(|(k, _)| !Self::same_key(&k.public_key, &public_key));
        Ok(())
    }
}
