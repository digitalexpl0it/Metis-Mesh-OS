//! Encrypted settings backups (`BACKUPS/BKPnnnnn.MBK`).
//!
//! Backups are written to the internal LittleFS volume (`/flash/BACKUPS`) first, so they work
//! with no microSD card. When `save_to_sd` is enabled and a card is mounted, the same file is
//! mirrored to `/sd/BACKUPS` as well. Restore looks at both places and uses the newest backup
//! (highest number); on a tie the internal copy wins.
//!
//! The passphrase overlay and its queue live in `metis_mesh_ui::passphrase`, shared with the
//! simulator. This module does the storage work: [`export`] and [`import`] are called from
//! the render loop, one frame after the "Working" state is drawn. PBKDF2 at
//! [`metis_mesh_core::backup::DEFAULT_ITERATIONS`] blocks for seconds on the ESP32-S3, so it
//! must never run inside a Slint callback.
//!
//! Every failure is returned as a [`BackupFailure`] with a message the user can act on.
//! Nothing reports success until the bytes read back from the storage match what was written.

use alloc::{format, string::String, vec::Vec};

use esp_hal::rng::Rng;
use metis_mesh_core::{
    backup::{
        backup_file_name, export_settings, highest_backup_index, import_settings,
        parse_backup_index, BackupError, DEFAULT_ITERATIONS, MAX_BACKUP_BYTES, NONCE_LEN,
        SALT_LEN,
    },
    settings::Settings,
};

use crate::flash_fs::{FlashFs, FsError};
use crate::sd::{SdError, SdService};

/// Directory (on both internal flash and the card) that holds backup files.
pub const DIR_BACKUPS: &str = "BACKUPS";

/// Why a backup operation did not complete. Each variant maps to one user-facing message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupFailure {
    NoCard,
    NoBackup,
    TooLarge,
    WrongPassphrase,
    Damaged,
    NewerImage(u8),
    NoFreeName,
    /// The microSD card is full.
    CardFull,
    /// Internal storage is full.
    InternalFull,
    /// Internal storage could not be mounted or read.
    InternalUnavailable,
    /// The storage did not return what was written. The partial file is removed.
    VerifyFailed,
    /// Read or write failed at the storage level. Retrying may succeed.
    Storage,
    /// A programming fault (for example a passphrase that slipped past the UI checks).
    Internal,
}

impl BackupFailure {
    /// Text shown in the Settings status line.
    pub fn message(&self) -> String {
        match self {
            Self::NoCard => String::from("No microSD card detected."),
            Self::NoBackup => String::from(
                "No backup found in internal storage or on the microSD card.",
            ),
            Self::TooLarge => String::from("That file is too large to be a valid backup."),
            Self::WrongPassphrase => String::from("Wrong passphrase, or the backup is damaged."),
            Self::Damaged => String::from("That backup file is damaged and cannot be read."),
            Self::NewerImage(v) => format!(
                "Backup was made by a newer firmware (settings v{v}). Update this device first."
            ),
            Self::NoFreeName => String::from("No free backup numbers left. Remove old backups."),
            Self::CardFull => String::from("The microSD card is full."),
            Self::InternalFull => {
                String::from("Internal storage is full. Remove old backups or files.")
            }
            Self::InternalUnavailable => {
                String::from("Internal storage could not be accessed. Try again.")
            }
            Self::VerifyFailed => String::from("Backup did not verify on storage. Try again."),
            Self::Storage => String::from("Could not access storage. Try again."),
            Self::Internal => String::from("Backup failed unexpectedly. Please report this."),
        }
    }
}

impl From<SdError> for BackupFailure {
    fn from(e: SdError) -> Self {
        match e {
            SdError::NoCard => Self::NoCard,
            SdError::Full => Self::CardFull,
            SdError::BadPath => Self::Internal,
            _ => Self::Storage,
        }
    }
}

impl From<FsError> for BackupFailure {
    fn from(e: FsError) -> Self {
        match e {
            FsError::NoSpace => Self::InternalFull,
            FsError::Invalid => Self::Internal,
            FsError::Mount | FsError::Corrupt | FsError::Io => Self::InternalUnavailable,
            FsError::NotFound | FsError::AlreadyExists => Self::Storage,
        }
    }
}

impl From<BackupError> for BackupFailure {
    fn from(e: BackupError) -> Self {
        match e {
            BackupError::AuthFailed => Self::WrongPassphrase,
            BackupError::NewerSettings(v) => Self::NewerImage(v),
            BackupError::PassphraseTooShort | BackupError::IterationsOutOfRange(_) => {
                Self::Internal
            }
            _ => Self::Damaged,
        }
    }
}

/// Where a backup copy lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Internal,
    Card,
}

impl Source {
    /// Short description for status messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::Internal => "internal storage",
            Self::Card => "microSD card",
        }
    }
}

/// Outcome of the microSD mirror during an export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardCopy {
    /// `save_to_sd` is off, so no card copy was requested.
    NotRequested,
    Saved,
    /// The card copy failed. The internal copy is still good.
    Failed(BackupFailure),
}

/// Result of a successful export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exported {
    pub name: String,
    pub card: CardCopy,
}

impl Exported {
    /// Status line text for the Settings overlay.
    pub fn summary(&self) -> String {
        match &self.card {
            CardCopy::NotRequested | CardCopy::Saved => {
                format!("Backup saved as {}.", self.name)
            }
            CardCopy::Failed(e) => format!(
                "Backup saved as {} in internal storage. microSD copy failed: {}",
                self.name,
                e.message()
            ),
        }
    }
}

/// A backup file found on one of the stores, before it is read.
struct Candidate {
    name: String,
    size: u32,
    source: Source,
}

/// Backup files on internal flash. A missing directory means no backups yet.
fn internal_candidates(flash: &mut FlashFs) -> Result<Vec<Candidate>, BackupFailure> {
    match flash.list(&format!("/{DIR_BACKUPS}")) {
        Ok(entries) => Ok(entries
            .into_iter()
            .filter(|e| !e.is_dir)
            .map(|e| Candidate {
                name: e.name,
                size: e.size,
                source: Source::Internal,
            })
            .collect()),
        Err(FsError::NotFound) => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// Backup files on the card. A missing directory means no backups yet.
fn card_candidates(sd: &mut SdService<'_, '_>) -> Result<Vec<Candidate>, BackupFailure> {
    match sd.list_dir(DIR_BACKUPS) {
        Ok(files) => Ok(files
            .into_iter()
            .map(|f| Candidate {
                name: f.name,
                size: f.size,
                source: Source::Card,
            })
            .collect()),
        Err(SdError::NotFound) => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// Writes `blob` to internal flash and reads it back. Removes the file if it does not match.
fn write_internal_verified(
    flash: &mut FlashFs,
    path: &str,
    blob: &[u8],
) -> Result<(), BackupFailure> {
    flash.write(path, blob)?;
    let verified = flash.read(path)?;
    if verified.as_deref() != Some(blob) {
        let _ = flash.remove(path);
        return Err(BackupFailure::VerifyFailed);
    }
    Ok(())
}

/// Writes `blob` to the card and reads it back. Removes the file if it does not match.
fn write_card_verified(
    sd: &mut SdService<'_, '_>,
    path: &str,
    blob: &[u8],
) -> Result<(), BackupFailure> {
    sd.write_file(path, blob)?;
    let verified = sd.read_file(path)?;
    if verified.as_deref() != Some(blob) {
        let _ = sd.remove_file(path);
        return Err(BackupFailure::VerifyFailed);
    }
    Ok(())
}

/// Encrypts `settings` under `passphrase` and writes it as the next free backup number.
///
/// The internal copy is always written and must verify. `card` is passed only when the user
/// has enabled `save_to_sd`; the card copy is best-effort and its failure is reported in
/// [`Exported::card`] without failing the whole backup.
pub fn export(
    flash: &mut FlashFs,
    card: Option<&mut SdService<'_, '_>>,
    settings: &Settings,
    passphrase: &[u8],
    rng: &mut Rng,
) -> Result<Exported, BackupFailure> {
    // Fresh salt and nonce per backup. The hardware RNG is only a true random source while
    // the ADC or radio is running; the battery ADC is enabled in `main`, see SPEC section 4.
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    rng.read(&mut salt);
    rng.read(&mut nonce);

    let blob = export_settings(passphrase, settings, DEFAULT_ITERATIONS, &salt, &nonce)?;

    // Numbering must not collide with any copy on either store.
    let mut taken: Vec<String> = internal_candidates(flash)?
        .into_iter()
        .map(|c| c.name)
        .collect();
    let mut card_status = CardCopy::NotRequested;
    let mut card_sd = match card {
        None => None,
        Some(sd) if !sd.is_mounted() => {
            card_status = CardCopy::Failed(BackupFailure::NoCard);
            None
        }
        Some(sd) => match card_candidates(sd) {
            Ok(found) => {
                taken.extend(found.into_iter().map(|c| c.name));
                Some(sd)
            }
            Err(e) => {
                card_status = CardCopy::Failed(e);
                None
            }
        },
    };

    let next = highest_backup_index(taken.iter().map(String::as_str))
        .checked_add(1)
        .ok_or(BackupFailure::NoFreeName)?;
    let name = backup_file_name(next).ok_or(BackupFailure::NoFreeName)?;
    let file = format!("{DIR_BACKUPS}/{name}");

    // Internal copy first: it must verify before anything is reported as saved.
    write_internal_verified(flash, &format!("/{file}"), &blob)?;

    if let Some(sd) = card_sd.as_mut() {
        card_status = match write_card_verified(sd, &file, &blob) {
            Ok(()) => CardCopy::Saved,
            Err(e) => CardCopy::Failed(e),
        };
    }

    Ok(Exported {
        name,
        card: card_status,
    })
}

/// Finds the newest backup (highest number) across internal flash and, when `card` is passed
/// and mounted, the card. Decrypts it and returns its name, the settings it carries, and where
/// it was read from. Nothing on the device is changed here; the caller applies the settings
/// only after this returns `Ok`.
///
/// If the newest copy cannot be read (I/O or size), the other copy with the same or next
/// number is tried. A wrong passphrase or a newer settings version stops the search at once.
pub fn import(
    flash: &mut FlashFs,
    card: Option<&mut SdService<'_, '_>>,
    passphrase: &[u8],
) -> Result<(String, Settings, Source), BackupFailure> {
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut last_err: Option<BackupFailure> = None;

    match internal_candidates(flash) {
        Ok(found) => candidates.extend(found),
        Err(e) => last_err = Some(e),
    }

    let mut card = card.filter(|sd| sd.is_mounted());
    if let Some(sd) = card.as_deref_mut() {
        match card_candidates(sd) {
            Ok(found) => candidates.extend(found),
            Err(e) => last_err = Some(e),
        }
    }

    // Keep only numbered backups, newest first. Internal flash sorts before the card on a tie.
    candidates.retain(|c| parse_backup_index(&c.name).is_some());
    metis_mesh_core::small_sort::insertion_sort_by(&mut candidates, |a, b| {
        let ia = parse_backup_index(&a.name).unwrap_or(0);
        let ib = parse_backup_index(&b.name).unwrap_or(0);
        ib.cmp(&ia).then_with(|| {
            let rank = |s: Source| match s {
                Source::Internal => 0u8,
                Source::Card => 1u8,
            };
            rank(a.source).cmp(&rank(b.source))
        })
    });

    if candidates.is_empty() && last_err.is_none() {
        return Err(BackupFailure::NoBackup);
    }

    for candidate in candidates {
        if candidate.size as usize > MAX_BACKUP_BYTES {
            last_err = Some(BackupFailure::TooLarge);
            continue;
        }
        let path = format!("{DIR_BACKUPS}/{}", candidate.name);
        let read = match candidate.source {
            Source::Internal => flash
                .read(&format!("/{path}"))
                .map_err(BackupFailure::from),
            Source::Card => match card.as_deref_mut() {
                Some(sd) => sd.read_file(&path).map_err(BackupFailure::from),
                None => Err(BackupFailure::NoCard),
            },
        };
        let blob = match read {
            Ok(Some(blob)) if blob.len() <= MAX_BACKUP_BYTES => blob,
            Ok(Some(_)) => {
                last_err = Some(BackupFailure::TooLarge);
                continue;
            }
            Ok(None) => {
                last_err = Some(BackupFailure::NoBackup);
                continue;
            }
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };

        match import_settings(passphrase, &blob) {
            Ok(settings) => return Ok((candidate.name, settings, candidate.source)),
            // These answers are about the passphrase or the firmware, not this copy's bytes,
            // so the other copy would give the same answer.
            Err(e @ (BackupError::AuthFailed | BackupError::NewerSettings(_))) => {
                return Err(e.into())
            }
            Err(e) => last_err = Some(e.into()),
        }
    }

    Err(last_err.unwrap_or(BackupFailure::NoBackup))
}
