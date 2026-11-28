//! Desktop stand-in for the microSD backup folder: `.cache/backups/BKPnnnnn.MBK`.
//!
//! Uses the same format, naming, and read-back verification as the firmware (`backup.rs`),
//! so a backup made in the simulator is a valid file for the device and the reverse.
//! Writes go to a `.tmp` file first and are renamed into place.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use metis_mesh_core::backup::{
    backup_file_name, export_settings, highest_backup_index, import_settings, parse_backup_index,
    BackupError, DEFAULT_ITERATIONS, MAX_BACKUP_BYTES, NONCE_LEN, SALT_LEN,
};
use metis_mesh_core::settings::Settings;

const DIR: &str = ".cache/backups";

/// Writes the next free backup and returns its file name.
pub fn export(settings: &Settings, passphrase: &[u8]) -> Result<String, String> {
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    random_into(&mut salt).map_err(|e| format!("Could not read random bytes: {e}"))?;
    random_into(&mut nonce).map_err(|e| format!("Could not read random bytes: {e}"))?;

    let blob = export_settings(passphrase, settings, DEFAULT_ITERATIONS, &salt, &nonce)
        .map_err(message)?;

    fs::create_dir_all(DIR).map_err(io_message)?;
    let names = list_names()?;
    let next = highest_backup_index(names.iter().map(String::as_str))
        .checked_add(1)
        .ok_or_else(|| "No free backup numbers left. Remove old backups.".to_string())?;
    let name = backup_file_name(next)
        .ok_or_else(|| "No free backup numbers left. Remove old backups.".to_string())?;
    let path = Path::new(DIR).join(&name);
    let tmp = Path::new(DIR).join(format!("{name}.tmp"));

    fs::write(&tmp, &blob).map_err(io_message)?;
    fs::rename(&tmp, &path).map_err(io_message)?;

    // Same rule as the device: report success only once the bytes read back match.
    let back = fs::read(&path).map_err(io_message)?;
    if back != blob {
        let _ = fs::remove_file(&path);
        return Err("Backup did not verify on disk. Try again.".to_string());
    }
    Ok(name)
}

/// Decrypts the newest backup and returns its name with the settings it carries.
pub fn import(passphrase: &[u8]) -> Result<(String, Settings), String> {
    let names = list_names()?;
    let newest = names
        .iter()
        .filter_map(|n| parse_backup_index(n).map(|i| (i, n)))
        .max_by_key(|(i, _)| *i)
        .map(|(_, n)| n.clone())
        .ok_or_else(|| format!("No backup found in {DIR}/."))?;

    let path: PathBuf = Path::new(DIR).join(&newest);
    let len = fs::metadata(&path).map_err(io_message)?.len() as usize;
    if len > MAX_BACKUP_BYTES {
        return Err("That file is too large to be a valid backup.".to_string());
    }
    let blob = fs::read(&path).map_err(io_message)?;
    let settings = import_settings(passphrase, &blob).map_err(message)?;
    Ok((newest, settings))
}

/// Names of the files in the backup folder. A missing folder is an empty list.
fn list_names() -> Result<Vec<String>, String> {
    let entries = match fs::read_dir(DIR) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_message(e)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_message)?;
        if entry.file_type().map_err(io_message)?.is_file() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    Ok(names)
}

/// Fills `buf` from the OS random source.
fn random_into(buf: &mut [u8]) -> io::Result<()> {
    fs::File::open("/dev/urandom")?.read_exact(buf)
}

fn io_message(e: io::Error) -> String {
    format!("Could not access the backup folder: {e}")
}

/// User-facing text for a core error. Mirrors the firmware's `BackupFailure` messages.
fn message(e: BackupError) -> String {
    match e {
        BackupError::AuthFailed => "Wrong passphrase, or the backup is damaged.".to_string(),
        BackupError::NewerSettings(v) => format!(
            "Backup was made by a newer firmware (settings v{v}). Update this device first."
        ),
        BackupError::PassphraseTooShort | BackupError::IterationsOutOfRange(_) => {
            "Backup failed unexpectedly. Please report this.".to_string()
        }
        _ => "That backup file is damaged and cannot be read.".to_string(),
    }
}
