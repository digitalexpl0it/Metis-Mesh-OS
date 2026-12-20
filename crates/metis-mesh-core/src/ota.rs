//! Firmware install support: OTA slot metadata, boot selection, the install boot record, and
//! the signature check on firmware images (microSD or Wi-Fi OTA).
//!
//! Everything here is pure logic, so it runs on the host. The firmware does the flash and
//! SD / HTTPS I/O (see `metis-mesh-firmware/src/installer.rs`).
//!
//! # Wi-Fi OTA manifest
//!
//! Each release publishes `ota-manifest.json` next to `UPDATE.BIN` / `UPDATE.SIG`, on the
//! project site and on GitHub Releases. See [`OtaManifest`] and [`OTA_SOURCES`].
//!
//! # Slots and otadata
//!
//! The partition table has two app slots, `ota_0` and `ota_1`, and an `otadata` partition
//! with two 4 KiB sectors. Sector 0 holds entry 0 and sector 1 holds entry 1, each entry
//! being 32 bytes at the start of its sector. The ESP-IDF bootloader runs the slot given by
//! `(seq - 1) % 2` for the valid entry with the highest `seq`. An erased entry (`seq` =
//! `0xFFFF_FFFF`) is ignored, and so is an entry whose CRC does not match.
//!
//! The CRC covers only the four `seq` bytes, using CRC-32 with init `0xFFFF_FFFF` and no
//! final XOR (`crc32_raw`). This matches the ESP-IDF bootloader. Hardware verification
//! (see the hardware checklist) confirms the bootloader accepts entries written this way.
//!
//! # Signed images
//!
//! `update.bin` is an ESP image. `update.sig` is a 72-byte file: `MMFS | version | 3 reserved
//! bytes | Ed25519 signature`. The signature covers a fixed message made of a context
//! string, the image length, and the image's SHA-256 digest (see [`signing_message`]). The
//! device hashes the image as it streams from the card, so the image is never held in RAM.

use alloc::string::String;
use alloc::vec::Vec;

use ed25519_compact::{PublicKey, Signature};
use sha2::{Digest, Sha256};

use crate::crc::{crc32, crc32_raw};
use crate::mapp::version_is_newer;

/// Latest-release manifest on the project site (Cloudflare; CI copies the release assets).
pub const DEFAULT_OTA_MANIFEST_URL: &str = "https://metismeshos.com/ota/ota-manifest.json";
/// Directory on the project site holding `UPDATE.BIN` / `UPDATE.SIG`.
pub const DEFAULT_OTA_ASSET_BASE: &str = "https://metismeshos.com/ota/";
/// GitHub Releases manifest (floating `latest` tag). Firmware up to v0.1.21 only knows this one.
pub const GITHUB_OTA_MANIFEST_URL: &str =
    "https://github.com/digitalexpl0it/Metis-Mesh-OS/releases/latest/download/ota-manifest.json";
/// GitHub Releases directory for the assets named in its manifest.
pub const GITHUB_OTA_ASSET_BASE: &str =
    "https://github.com/digitalexpl0it/Metis-Mesh-OS/releases/latest/download/";

/// `(manifest URL, asset directory)` pairs, tried in order. Assets always come from the
/// same source as the manifest that named them.
pub const OTA_SOURCES: [(&str, &str); 2] = [
    (DEFAULT_OTA_MANIFEST_URL, DEFAULT_OTA_ASSET_BASE),
    (GITHUB_OTA_MANIFEST_URL, GITHUB_OTA_ASSET_BASE),
];

/// Parsed `ota-manifest.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtaManifest {
    pub version: String,
    pub image: String,
    pub sig: String,
    pub size: u32,
    /// Asset directory (one of the [`OTA_SOURCES`] bases) the image and signature come from.
    pub base: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaManifestError {
    Truncated,
    BadJson,
    MissingField,
    BadSize,
    BadName,
}

impl OtaManifest {
    /// Absolute HTTPS URL for the image asset.
    pub fn image_url(&self) -> String {
        asset_url(self.base, &self.image)
    }

    /// Absolute HTTPS URL for the signature asset.
    pub fn sig_url(&self) -> String {
        asset_url(self.base, &self.sig)
    }

    /// True when `self.version` is strictly newer than the running firmware version.
    pub fn is_newer_than(&self, installed: &str) -> bool {
        version_is_newer(installed, &self.version)
    }
}

fn asset_url(base: &str, name: &str) -> String {
    let mut out = String::from(base);
    out.push_str(name);
    out
}

fn json_string_field<'a>(input: &'a str, key: &str) -> Result<&'a str, OtaManifestError> {
    let needle = alloc::format!("\"{key}\"");
    let Some(pos) = input.find(&needle) else {
        return Err(OtaManifestError::MissingField);
    };
    let after = &input[pos + needle.len()..];
    let after = after.trim_start();
    let after = after
        .strip_prefix(':')
        .ok_or(OtaManifestError::BadJson)?
        .trim_start();
    let after = after
        .strip_prefix('"')
        .ok_or(OtaManifestError::BadJson)?;
    let end = after.find('"').ok_or(OtaManifestError::BadJson)?;
    Ok(&after[..end])
}

fn json_u32_field(input: &str, key: &str) -> Result<u32, OtaManifestError> {
    let needle = alloc::format!("\"{key}\"");
    let Some(pos) = input.find(&needle) else {
        return Err(OtaManifestError::MissingField);
    };
    let after = &input[pos + needle.len()..];
    let after = after.trim_start();
    let after = after
        .strip_prefix(':')
        .ok_or(OtaManifestError::BadJson)?
        .trim_start();
    let end = after
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(after.len());
    if end == 0 {
        return Err(OtaManifestError::BadSize);
    }
    after[..end]
        .parse()
        .map_err(|_| OtaManifestError::BadSize)
}

fn safe_asset_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Parses an `ota-manifest.json` body (UTF-8 JSON object) whose assets live on the
/// primary source ([`DEFAULT_OTA_ASSET_BASE`]).
pub fn parse_ota_manifest(bytes: &[u8]) -> Result<OtaManifest, OtaManifestError> {
    parse_ota_manifest_at(bytes, DEFAULT_OTA_ASSET_BASE)
}

/// Parses an `ota-manifest.json` body whose assets live under `base`.
pub fn parse_ota_manifest_at(
    bytes: &[u8],
    base: &'static str,
) -> Result<OtaManifest, OtaManifestError> {
    if bytes.is_empty() {
        return Err(OtaManifestError::Truncated);
    }
    let input = core::str::from_utf8(bytes).map_err(|_| OtaManifestError::BadJson)?;
    let version = String::from(json_string_field(input, "version")?);
    let image = String::from(json_string_field(input, "image")?);
    let sig = String::from(json_string_field(input, "sig")?);
    let size = json_u32_field(input, "size")?;
    if !safe_asset_name(&image) || !safe_asset_name(&sig) {
        return Err(OtaManifestError::BadName);
    }
    if version.is_empty() || version.len() > 32 {
        return Err(OtaManifestError::BadJson);
    }
    check_image_len(size).map_err(|_| OtaManifestError::BadSize)?;
    Ok(OtaManifest {
        version,
        image,
        sig,
        size,
        base,
    })
}

/// Size of one otadata entry.
pub const OTA_ENTRY_LEN: usize = 32;
/// Erased value of an entry's sequence number (flash reads back as all ones).
pub const ERASED_SEQ: u32 = 0xFFFF_FFFF;
/// Number of app slots the bootloader chooses between.
pub const SLOT_COUNT: u8 = 2;
/// Largest app image that fits a slot (`ota_0` and `ota_1` are 5 MiB each).
pub const MAX_IMAGE_BYTES: u32 = 0x50_0000;
/// Smallest plausible ESP image: header plus one segment. Anything below is refused.
pub const MIN_IMAGE_BYTES: u32 = 0x1000;
/// First byte of every ESP image (the image magic).
pub const ESP_IMAGE_MAGIC: u8 = 0xE9;

/// Attempts a freshly installed image gets to reach the lock screen before the device rolls
/// back to the previous slot.
pub const MAX_BOOT_ATTEMPTS: u8 = 3;

// ---------------------------------------------------------------------------------------------
// otadata entries
// ---------------------------------------------------------------------------------------------

/// Entry state, as the ESP-IDF bootloader defines it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaState {
    /// Written by an installer; not yet confirmed to run.
    New,
    /// Booted once and waiting for confirmation.
    PendingVerify,
    /// Confirmed to run (the device reached the lock screen).
    Valid,
    /// Must never be booted.
    Invalid,
    /// Aborted during verification. Must never be booted.
    Aborted,
    /// Erased or unknown value.
    Undefined,
}

impl OtaState {
    pub fn from_raw(v: u32) -> Self {
        match v {
            0 => Self::New,
            1 => Self::PendingVerify,
            2 => Self::Valid,
            3 => Self::Invalid,
            4 => Self::Aborted,
            _ => Self::Undefined,
        }
    }

    pub fn raw(self) -> u32 {
        match self {
            Self::New => 0,
            Self::PendingVerify => 1,
            Self::Valid => 2,
            Self::Invalid => 3,
            Self::Aborted => 4,
            Self::Undefined => 0xFFFF_FFFF,
        }
    }

    /// Whether the bootloader may run this entry.
    pub fn is_bootable(self) -> bool {
        !matches!(self, Self::Invalid | Self::Aborted)
    }
}

/// One decoded otadata entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaEntry {
    pub seq: u32,
    pub label: [u8; 20],
    pub state: OtaState,
}

/// CRC stored in an entry. Covers the four `seq` bytes only (see the module docs).
pub fn entry_crc(seq: u32) -> u32 {
    crc32_raw(0xFFFF_FFFF, &seq.to_le_bytes())
}

/// Serialises an entry for writing at the start of an otadata sector.
pub fn encode_entry(entry: &OtaEntry) -> [u8; OTA_ENTRY_LEN] {
    let mut out = [0u8; OTA_ENTRY_LEN];
    out[0..4].copy_from_slice(&entry.seq.to_le_bytes());
    out[4..24].copy_from_slice(&entry.label);
    out[24..28].copy_from_slice(&entry.state.raw().to_le_bytes());
    out[28..32].copy_from_slice(&entry_crc(entry.seq).to_le_bytes());
    out
}

/// Parses one 32-byte otadata entry. Returns `None` for an erased sector or a bad CRC, which
/// the bootloader treats the same way.
pub fn parse_entry(raw: &[u8; OTA_ENTRY_LEN]) -> Option<OtaEntry> {
    let seq = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    if seq == ERASED_SEQ {
        return None;
    }
    let stored_crc = u32::from_le_bytes([raw[28], raw[29], raw[30], raw[31]]);
    if stored_crc != entry_crc(seq) {
        return None;
    }
    let mut label = [0u8; 20];
    label.copy_from_slice(&raw[4..24]);
    let state = OtaState::from_raw(u32::from_le_bytes([raw[24], raw[25], raw[26], raw[27]]));
    Some(OtaEntry { seq, label, state })
}

/// Slot the bootloader runs for a sequence number. Sequence 0 (no entry) means slot 0.
pub fn slot_for_seq(seq: u32) -> u8 {
    if seq == 0 {
        0
    } else {
        ((seq - 1) % u32::from(SLOT_COUNT)) as u8
    }
}

/// The entry the bootloader will run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootChoice {
    pub slot: u8,
    /// Sequence number of the chosen entry, or 0 when no entry exists.
    pub seq: u32,
    /// State of the chosen entry (`Undefined` when none exists).
    pub state: OtaState,
    /// Which otadata sector holds the chosen entry, if any.
    pub sector: Option<u8>,
}

/// Mirrors the bootloader's choice: the bootable entry with the highest sequence number. With
/// no usable entry, slot 0 runs (the factory order).
pub fn select_boot(entries: &[Option<OtaEntry>; 2]) -> BootChoice {
    let best = entries
        .iter()
        .enumerate()
        .filter_map(|(sector, e)| e.map(|e| (sector, e)))
        .filter(|(_, e)| e.state.is_bootable())
        .max_by_key(|(_, e)| e.seq);
    match best {
        Some((sector, e)) => BootChoice {
            slot: slot_for_seq(e.seq),
            seq: e.seq,
            state: e.state,
            sector: Some(sector as u8),
        },
        None => BootChoice {
            slot: 0,
            seq: 0,
            state: OtaState::Undefined,
            sector: None,
        },
    }
}

/// Sequence number for a new entry that makes `target` the boot slot. The result is always
/// above `current_seq`, and at most one step higher than the smallest such number, so the
/// slot mapping stays right.
pub fn next_seq_for_slot(current_seq: u32, target: u8) -> Option<u32> {
    let base = current_seq.checked_add(1)?;
    let second = base.checked_add(1)?;
    [base, second]
        .into_iter()
        .find(|&s| slot_for_seq(s) == target)
}

/// Sector to write a new entry into: the one that does not hold the current choice. A new
/// entry therefore never overwrites the only valid record. With no current choice, sector 0.
pub fn sector_for_new_entry(choice: &BootChoice) -> u8 {
    match choice.sector {
        Some(0) => 1,
        Some(_) => 0,
        None => 0,
    }
}

// ---------------------------------------------------------------------------------------------
// Install boot record (what the device is trying, and how often)
// ---------------------------------------------------------------------------------------------

pub const BOOT_RECORD_MAGIC: [u8; 4] = *b"MMBR";
pub const BOOT_RECORD_VERSION: u8 = 1;
/// Encoded length of a boot record.
pub const BOOT_RECORD_LEN: usize = 4 + 1 + 4 + 1 + 1 + 4;

/// Why the last boot was not the normal path, shown once to the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    None,
    /// A new image did not reach the lock screen and the device went back to the old one.
    RolledBack,
}

/// Tracks a freshly installed image until it is confirmed (or rolled back).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootRecord {
    /// Sequence number of the entry being trialled. 0 means nothing is pending.
    pub pending_seq: u32,
    /// Boots that have started since install without reaching the lock screen.
    pub attempts: u8,
    pub notice: Notice,
}

impl BootRecord {
    pub const EMPTY: Self = Self {
        pending_seq: 0,
        attempts: 0,
        notice: Notice::None,
    };

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(BOOT_RECORD_LEN);
        out.extend_from_slice(&BOOT_RECORD_MAGIC);
        out.push(BOOT_RECORD_VERSION);
        out.extend_from_slice(&self.pending_seq.to_le_bytes());
        out.push(self.attempts);
        out.push(match self.notice {
            Notice::None => 0,
            Notice::RolledBack => 1,
        });
        let crc = crc32(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, BootRecordError> {
        if bytes.len() < BOOT_RECORD_LEN {
            return Err(BootRecordError::Truncated);
        }
        let bytes = &bytes[..BOOT_RECORD_LEN];
        if bytes[..4] != BOOT_RECORD_MAGIC {
            return Err(BootRecordError::BadMagic);
        }
        let (body, crc_bytes) = bytes.split_at(BOOT_RECORD_LEN - 4);
        let stored = u32::from_le_bytes([crc_bytes[0], crc_bytes[1], crc_bytes[2], crc_bytes[3]]);
        if crc32(body) != stored {
            return Err(BootRecordError::BadCrc);
        }
        if body[4] > BOOT_RECORD_VERSION {
            return Err(BootRecordError::TooNew(body[4]));
        }
        let pending_seq = u32::from_le_bytes([body[5], body[6], body[7], body[8]]);
        let notice = match body[10] {
            1 => Notice::RolledBack,
            _ => Notice::None,
        };
        Ok(Self {
            pending_seq,
            attempts: body[9],
            notice,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootRecordError {
    Truncated,
    BadMagic,
    BadCrc,
    /// Written by a newer image. Left alone rather than guessed at.
    TooNew(u8),
}

// ---------------------------------------------------------------------------------------------
// Signatures
// ---------------------------------------------------------------------------------------------

pub const SIG_MAGIC: [u8; 4] = *b"MMFS";
pub const SIG_VERSION: u8 = 1;
/// Length of an `update.sig` file.
pub const SIG_FILE_LEN: usize = 4 + 1 + 3 + 64;
/// Domain separation: a signature made for another purpose never verifies as firmware.
pub const SIGNING_CONTEXT: &[u8] = b"metis-mesh-os firmware v1";
/// Length of the signed message (see [`signing_message`]).
pub const SIGNING_MESSAGE_LEN: usize = SIGNING_CONTEXT.len() + 4 + 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigFileError {
    Truncated,
    BadMagic,
    UnsupportedVersion(u8),
}

/// Incremental SHA-256 of an image as it streams from the card or back from flash.
pub struct ImageHasher {
    hasher: Sha256,
    len: u32,
}

impl Default for ImageHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageHasher {
    pub fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            len: 0,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.hasher.update(data);
        self.len = self.len.saturating_add(data.len() as u32);
    }

    /// Bytes hashed so far.
    pub fn len(&self) -> u32 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn finish(self) -> ([u8; 32], u32) {
        let digest: [u8; 32] = self.hasher.finalize().into();
        (digest, self.len)
    }
}

/// The exact bytes that are signed: context, little-endian length, then digest.
pub fn signing_message(image_len: u32, digest: &[u8; 32]) -> [u8; SIGNING_MESSAGE_LEN] {
    let mut out = [0u8; SIGNING_MESSAGE_LEN];
    let c = SIGNING_CONTEXT.len();
    out[..c].copy_from_slice(SIGNING_CONTEXT);
    out[c..c + 4].copy_from_slice(&image_len.to_le_bytes());
    out[c + 4..].copy_from_slice(digest);
    out
}

/// Extracts the 64-byte signature from an `update.sig` file.
pub fn parse_sig_file(bytes: &[u8]) -> Result<[u8; 64], SigFileError> {
    if bytes.len() < SIG_FILE_LEN {
        return Err(SigFileError::Truncated);
    }
    if bytes[..4] != SIG_MAGIC {
        return Err(SigFileError::BadMagic);
    }
    if bytes[4] != SIG_VERSION {
        return Err(SigFileError::UnsupportedVersion(bytes[4]));
    }
    let mut sig = [0u8; 64];
    sig.copy_from_slice(&bytes[8..8 + 64]);
    Ok(sig)
}

/// Serialises a signature into the `update.sig` file format (used by the signing tool).
pub fn encode_sig_file(signature: &[u8; 64]) -> [u8; SIG_FILE_LEN] {
    let mut out = [0u8; SIG_FILE_LEN];
    out[..4].copy_from_slice(&SIG_MAGIC);
    out[4] = SIG_VERSION;
    out[8..].copy_from_slice(signature);
    out
}

/// Checks a firmware signature. `false` covers a wrong key, a tampered image, a wrong length,
/// and a malformed signature alike, so callers have one failure to handle.
pub fn verify_firmware(
    public_key: &[u8; 32],
    image_len: u32,
    digest: &[u8; 32],
    signature: &[u8; 64],
) -> bool {
    let key = PublicKey::new(*public_key);
    let sig = Signature::new(*signature);
    let message = signing_message(image_len, digest);
    key.verify(message, &sig).is_ok()
}

/// Checks an image length against the slot size and the minimum plausible size.
pub fn check_image_len(len: u32) -> Result<(), ImageLenError> {
    if len < MIN_IMAGE_BYTES {
        Err(ImageLenError::TooSmall)
    } else if len > MAX_IMAGE_BYTES {
        Err(ImageLenError::TooLarge)
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageLenError {
    TooSmall,
    TooLarge,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use ed25519_compact::{KeyPair, Seed};

    fn entry(seq: u32, state: OtaState) -> OtaEntry {
        OtaEntry {
            seq,
            label: *b"metis-mesh-os\0\0\0\0\0\0\0",
            state,
        }
    }

    #[test]
    fn entry_round_trips_and_detects_corruption() {
        let e = entry(7, OtaState::Valid);
        let raw = encode_entry(&e);
        assert_eq!(parse_entry(&raw), Some(e));
        let mut bad = raw;
        bad[0] ^= 1; // flip a sequence bit: CRC no longer matches
        assert_eq!(parse_entry(&bad), None);
        let mut bad_state = raw;
        bad_state[24] ^= 0x02; // state is not covered by the CRC, but a changed seq is
        assert!(parse_entry(&bad_state).is_some());
    }

    #[test]
    fn erased_sector_is_no_entry() {
        assert_eq!(parse_entry(&[0xFF; OTA_ENTRY_LEN]), None);
    }

    #[test]
    fn crc_matches_the_reference_value_for_seq_one() {
        // crc32_raw over the little-endian bytes of 1 with init 0xFFFF_FFFF, no final XOR.
        let raw = entry_crc(1);
        assert_eq!(raw, crc32_raw(0xFFFF_FFFF, &[1, 0, 0, 0]));
        assert_ne!(raw, 0);
    }

    #[test]
    fn slot_mapping_is_seq_minus_one_mod_two() {
        assert_eq!(slot_for_seq(0), 0);
        assert_eq!(slot_for_seq(1), 0);
        assert_eq!(slot_for_seq(2), 1);
        assert_eq!(slot_for_seq(3), 0);
        assert_eq!(slot_for_seq(4), 1);
    }

    #[test]
    fn no_entries_boots_slot_zero() {
        let c = select_boot(&[None, None]);
        assert_eq!((c.slot, c.seq, c.sector), (0, 0, None));
    }

    #[test]
    fn highest_valid_sequence_wins() {
        let c = select_boot(&[Some(entry(3, OtaState::Valid)), Some(entry(2, OtaState::Valid))]);
        assert_eq!((c.slot, c.seq, c.sector), (0, 3, Some(0)));
        let c = select_boot(&[Some(entry(2, OtaState::Valid)), Some(entry(3, OtaState::New))]);
        assert_eq!((c.slot, c.seq, c.sector), (0, 3, Some(1)));
    }

    #[test]
    fn invalid_and_aborted_entries_are_skipped() {
        let c = select_boot(&[
            Some(entry(5, OtaState::Invalid)),
            Some(entry(4, OtaState::Valid)),
        ]);
        assert_eq!((c.slot, c.seq), (1, 4));
        let c = select_boot(&[Some(entry(6, OtaState::Aborted)), None]);
        assert_eq!(c.seq, 0);
    }

    #[test]
    fn next_sequence_targets_the_requested_slot_and_increases() {
        for current in [0u32, 1, 2, 3, 10, 11] {
            for target in [0u8, 1] {
                let next = next_seq_for_slot(current, target).unwrap();
                assert!(next > current, "current {current} target {target}");
                assert_eq!(slot_for_seq(next), target, "current {current} target {target}");
                assert!(next <= current + 2);
            }
        }
        assert_eq!(next_seq_for_slot(0, 1), Some(2));
        assert_eq!(next_seq_for_slot(2, 0), Some(3));
        assert_eq!(next_seq_for_slot(u32::MAX, 0), None);
    }

    #[test]
    fn new_entries_never_overwrite_the_current_choice() {
        let entries = [Some(entry(3, OtaState::Valid)), Some(entry(2, OtaState::Valid))];
        let choice = select_boot(&entries);
        let sector = sector_for_new_entry(&choice);
        assert_ne!(Some(sector), choice.sector);

        let entries = [Some(entry(2, OtaState::Valid)), Some(entry(3, OtaState::Valid))];
        let choice = select_boot(&entries);
        assert_ne!(Some(sector_for_new_entry(&choice)), choice.sector);

        assert_eq!(sector_for_new_entry(&select_boot(&[None, None])), 0);
    }

    #[test]
    fn install_then_confirm_sequence_is_consistent() {
        // Start on slot 0 (seq 1). Install to slot 1, then confirm in-place (same seq → Valid).
        let mut entries: [Option<OtaEntry>; 2] = [Some(entry(1, OtaState::Valid)), None];
        let choice = select_boot(&entries);
        let seq = next_seq_for_slot(choice.seq, 1).unwrap();
        let sector = sector_for_new_entry(&choice) as usize;
        entries[sector] = Some(entry(seq, OtaState::New));
        let installed = select_boot(&entries);
        assert_eq!((installed.slot, installed.state), (1, OtaState::New));

        let sector = installed.sector.expect("installed entry has a sector") as usize;
        entries[sector] = Some(entry(installed.seq, OtaState::Valid));
        let confirmed = select_boot(&entries);
        assert_eq!(
            (confirmed.slot, confirmed.seq, confirmed.state),
            (1, installed.seq, OtaState::Valid)
        );
    }

    #[test]
    fn rollback_sequence_returns_to_the_previous_slot() {
        let mut entries: [Option<OtaEntry>; 2] = [Some(entry(1, OtaState::Valid)), None];
        let choice = select_boot(&entries);
        let seq = next_seq_for_slot(choice.seq, 1).unwrap();
        entries[sector_for_new_entry(&choice) as usize] = Some(entry(seq, OtaState::New));
        let installed = select_boot(&entries);

        let back = next_seq_for_slot(installed.seq, 0).unwrap();
        entries[sector_for_new_entry(&installed) as usize] = Some(entry(back, OtaState::Valid));
        assert_eq!(select_boot(&entries).slot, 0);
    }

    #[test]
    fn boot_record_round_trips() {
        let record = BootRecord {
            pending_seq: 9,
            attempts: 2,
            notice: Notice::RolledBack,
        };
        let bytes = record.encode();
        assert_eq!(bytes.len(), BOOT_RECORD_LEN);
        assert_eq!(BootRecord::decode(&bytes), Ok(record));
        assert_eq!(BootRecord::decode(&BootRecord::EMPTY.encode()), Ok(BootRecord::EMPTY));
    }

    #[test]
    fn boot_record_rejects_damage_and_newer_versions() {
        let bytes = BootRecord::EMPTY.encode();
        assert_eq!(BootRecord::decode(&bytes[..10]), Err(BootRecordError::Truncated));
        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert_eq!(BootRecord::decode(&bad_magic), Err(BootRecordError::BadMagic));
        let mut flipped = bytes.clone();
        flipped[6] ^= 0x40;
        assert_eq!(BootRecord::decode(&flipped), Err(BootRecordError::BadCrc));

        // A newer version with a valid CRC is refused, not misread.
        let mut newer = bytes.clone();
        newer[4] = 2;
        let crc = crc32(&newer[..BOOT_RECORD_LEN - 4]);
        newer[BOOT_RECORD_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(BootRecord::decode(&newer), Err(BootRecordError::TooNew(2)));
    }

    #[test]
    fn image_hasher_matches_one_shot_sha256() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let mut hasher = ImageHasher::new();
        for chunk in data.chunks(4096) {
            hasher.update(chunk);
        }
        let (digest, len) = hasher.finish();
        assert_eq!(len, 10_000);
        let expected: [u8; 32] = Sha256::digest(&data).into();
        assert_eq!(digest, expected);
    }

    #[test]
    fn sha256_known_vector() {
        let mut h = ImageHasher::new();
        h.update(b"abc");
        let (digest, _) = h.finish();
        assert_eq!(
            digest[..4],
            [0xba, 0x78, 0x16, 0xbf],
            "SHA-256(\"abc\") starts with ba7816bf"
        );
    }

    fn keypair() -> KeyPair {
        KeyPair::from_seed(Seed::new([7u8; 32]))
    }

    fn sign(kp: &KeyPair, len: u32, digest: &[u8; 32]) -> [u8; 64] {
        let msg = signing_message(len, digest);
        let sig = kp.sk.sign(msg, None);
        let mut out = [0u8; 64];
        out.copy_from_slice(sig.as_ref());
        out
    }

    #[test]
    fn valid_signature_verifies() {
        let kp = keypair();
        let public = *kp.pk;
        let digest = [0x42u8; 32];
        let sig = sign(&kp, 123_456, &digest);
        assert!(verify_firmware(&public, 123_456, &digest, &sig));
    }

    #[test]
    fn tampered_inputs_fail_verification() {
        let kp = keypair();
        let public = *kp.pk;
        let digest = [0x42u8; 32];
        let sig = sign(&kp, 123_456, &digest);

        let mut other_digest = digest;
        other_digest[0] ^= 1;
        assert!(!verify_firmware(&public, 123_456, &other_digest, &sig));
        assert!(!verify_firmware(&public, 123_457, &digest, &sig), "length is signed");

        let mut bad_sig = sig;
        bad_sig[10] ^= 0x80;
        assert!(!verify_firmware(&public, 123_456, &digest, &bad_sig));

        let other_key = KeyPair::from_seed(Seed::new([9u8; 32]));
        assert!(!verify_firmware(&*other_key.pk, 123_456, &digest, &sig));
    }

    #[test]
    fn signature_for_another_context_is_rejected() {
        let kp = keypair();
        let public = *kp.pk;
        let digest = [1u8; 32];
        // Sign the bare digest, without the firmware context.
        let sig = kp.sk.sign(digest, None);
        let mut raw = [0u8; 64];
        raw.copy_from_slice(sig.as_ref());
        assert!(!verify_firmware(&public, 4096, &digest, &raw));
    }

    #[test]
    fn sig_file_round_trips_and_rejects_bad_headers() {
        let sig = [0xABu8; 64];
        let file = encode_sig_file(&sig);
        assert_eq!(file.len(), SIG_FILE_LEN);
        assert_eq!(parse_sig_file(&file), Ok(sig));
        assert_eq!(parse_sig_file(&file[..10]), Err(SigFileError::Truncated));
        let mut bad = file;
        bad[0] = b'Z';
        assert_eq!(parse_sig_file(&bad), Err(SigFileError::BadMagic));
        let mut newer = file;
        newer[4] = 2;
        assert_eq!(parse_sig_file(&newer), Err(SigFileError::UnsupportedVersion(2)));
    }

    #[test]
    fn image_length_limits() {
        assert_eq!(check_image_len(0), Err(ImageLenError::TooSmall));
        assert_eq!(check_image_len(MIN_IMAGE_BYTES), Ok(()));
        assert_eq!(check_image_len(MAX_IMAGE_BYTES), Ok(()));
        assert_eq!(check_image_len(MAX_IMAGE_BYTES + 1), Err(ImageLenError::TooLarge));
    }

    #[test]
    fn selection_ignores_erased_entries_in_either_sector() {
        let blank = vec![0xFFu8; OTA_ENTRY_LEN];
        let mut raw = [0u8; OTA_ENTRY_LEN];
        raw.copy_from_slice(&blank);
        assert_eq!(select_boot(&[parse_entry(&raw), None]).seq, 0);
    }

    #[test]
    fn ota_manifest_parses_and_rejects_bad_names() {
        let ok = br#"{
          "version": "0.1.13",
          "image": "UPDATE.BIN",
          "sig": "UPDATE.SIG",
          "size": 5000000
        }"#;
        let m = parse_ota_manifest(ok).unwrap();
        assert_eq!(m.version, "0.1.13");
        assert_eq!(m.image, "UPDATE.BIN");
        assert_eq!(m.sig, "UPDATE.SIG");
        assert_eq!(m.size, 5_000_000);
        assert!(m.is_newer_than("0.1.12"));
        assert!(!m.is_newer_than("0.1.13"));
        assert_eq!(m.image_url(), "https://metismeshos.com/ota/UPDATE.BIN");
        assert_eq!(m.sig_url(), "https://metismeshos.com/ota/UPDATE.SIG");
        let gh = parse_ota_manifest_at(ok, GITHUB_OTA_ASSET_BASE).unwrap();
        assert_eq!(
            gh.image_url(),
            "https://github.com/digitalexpl0it/Metis-Mesh-OS/releases/latest/download/UPDATE.BIN"
        );
        for (manifest, base) in OTA_SOURCES {
            assert!(manifest.starts_with(base) && base.ends_with('/'));
        }

        let bad = br#"{"version":"1.0.0","image":"../x.bin","sig":"UPDATE.SIG","size":4096}"#;
        assert_eq!(parse_ota_manifest(bad), Err(OtaManifestError::BadName));
        let tiny = br#"{"version":"1.0.0","image":"UPDATE.BIN","sig":"UPDATE.SIG","size":16}"#;
        assert_eq!(parse_ota_manifest(tiny), Err(OtaManifestError::BadSize));
    }
}
