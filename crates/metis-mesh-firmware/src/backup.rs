//! Encrypted settings backups on the microSD card (`BACKUPS/BKPnnnnn.MBK`).
//!
//! The passphrase overlay and its queue live in `metis_mesh_ui::passphrase`, shared with the
//! simulator. This module does the card-side work: [`export`] and [`import`] are called from
//! the render loop, one frame after the "Working" state is drawn. PBKDF2 at
//! [`metis_mesh_core::backup::DEFAULT_ITERATIONS`] blocks for seconds on the ESP32-S3, so it
//! must never run inside a Slint callback.
//!
//! Every failure is returned as a [`BackupFailure`] with a message the user can act on.
//! Nothing reports success until the bytes read back from the card match what was written.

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

use crate::sd::{DirFile, SdError, SdService};

/// Directory on the card that holds backup files.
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
    CardFull,
    /// The card did not return what was written. The partial file is removed.
    VerifyFailed,
    /// Read or write failed at the card level. Retrying may succeed.
    Storage,
    /// A programming fault (for example a passphrase that slipped past the UI checks).
    Internal,
}

impl BackupFailure {
    /// Text shown in the Settings status line.
    pub fn message(&self) -> String {
        match self {
            Self::NoCard => String::from("No microSD card detected."),
            Self::NoBackup => String::from("No backup found in /sd/backups/."),
            Self::TooLarge => String::from("That file is too large to be a valid backup."),
            Self::WrongPassphrase => String::from("Wrong passphrase, or the backup is damaged."),
            Self::Damaged => String::from("That backup file is damaged and cannot be read."),
            Self::NewerImage(v) => format!(
                "Backup was made by a newer firmware (settings v{v}). Update this device first."
            ),
            Self::NoFreeName => String::from("No free backup numbers left. Remove old backups."),
            Self::CardFull => String::from("The microSD card is full."),
            Self::VerifyFailed => String::from("Backup did not verify on the card. Try again."),
            Self::Storage => String::from("Could not access the microSD card. Try again."),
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

/// Lists `BACKUPS/`. A missing directory simply means no backups yet.
fn list(sd: &mut SdService<'_, '_>) -> Result<Vec<DirFile>, BackupFailure> {
    match sd.list_dir(DIR_BACKUPS) {
        Ok(files) => Ok(files),
        Err(SdError::NotFound) => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// Encrypts `settings` under `passphrase` and writes it as the next free backup file.
/// Returns the file name (for example `BKP00002.MBK`).
pub fn export(
    sd: &mut SdService<'_, '_>,
    settings: &Settings,
    passphrase: &[u8],
    rng: &mut Rng,
) -> Result<String, BackupFailure> {
    if !sd.is_mounted() {
        return Err(BackupFailure::NoCard);
    }

    // Fresh salt and nonce per backup. The hardware RNG is only a true random source while
    // the ADC or radio is running; the battery ADC is enabled in `main`, see SPEC section 4.
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    rng.read(&mut salt);
    rng.read(&mut nonce);

    let blob = export_settings(passphrase, settings, DEFAULT_ITERATIONS, &salt, &nonce)?;

    let existing = list(sd)?;
    let next = highest_backup_index(existing.iter().map(|f| f.name.as_str()))
        .checked_add(1)
        .ok_or(BackupFailure::NoFreeName)?;
    let name = backup_file_name(next).ok_or(BackupFailure::NoFreeName)?;
    let path = format!("{DIR_BACKUPS}/{name}");

    sd.write_file(&path, &blob)?;

    // Read back before reporting success. A short or corrupted write must not look like a
    // good backup, because the user may delete the device's settings on the strength of it.
    let verified = sd.read_file(&path)?;
    if verified.as_deref() != Some(blob.as_slice()) {
        let _ = sd.remove_file(&path);
        return Err(BackupFailure::VerifyFailed);
    }
    Ok(name)
}

/// Finds the newest backup on the card (highest number), decrypts it, and returns its name
/// with the settings it carries. Nothing on the device is changed here; the caller applies
/// the settings only after this returns `Ok`.
pub fn import(
    sd: &mut SdService<'_, '_>,
    passphrase: &[u8],
) -> Result<(String, Settings), BackupFailure> {
    if !sd.is_mounted() {
        return Err(BackupFailure::NoCard);
    }
    let files = list(sd)?;
    let newest = files
        .iter()
        .filter_map(|f| parse_backup_index(&f.name).map(|index| (index, f)))
        .max_by_key(|(index, _)| *index)
        .map(|(_, f)| f)
        .ok_or(BackupFailure::NoBackup)?;

    if newest.size as usize > MAX_BACKUP_BYTES {
        return Err(BackupFailure::TooLarge);
    }
    let path = format!("{DIR_BACKUPS}/{}", newest.name);
    let blob = sd.read_file(&path)?.ok_or(BackupFailure::NoBackup)?;
    if blob.len() > MAX_BACKUP_BYTES {
        return Err(BackupFailure::TooLarge);
    }

    let settings = import_settings(passphrase, &blob)?;
    Ok((newest.name.clone(), settings))
}
