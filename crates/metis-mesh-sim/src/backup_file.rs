//! Desktop stand-in for the device backup stores.
//!
//! - Internal flash (always): `.cache/flash/BACKUPS/BKPnnnnn.MBK`
//! - microSD card (only when Save to microSD is on): `.cache/backups/BKPnnnnn.MBK`
//!
//! Uses the same format, naming, and read-back verification as the firmware (`backup.rs`),
//! so a backup made in the simulator is a valid file for the device and the reverse.
//! Writes go to a `.tmp` file first and are renamed into place. Restore uses the newest
//! number across both folders; on a tie the internal copy wins.

use std::fs;
use std::io::{self, Read};
use std::path::Path;

use metis_mesh_core::backup::{
    backup_file_name, export_settings, highest_backup_index, import_settings, parse_backup_index,
    BackupError, DEFAULT_ITERATIONS, MAX_BACKUP_BYTES, NONCE_LEN, SALT_LEN,
};
use metis_mesh_core::settings::Settings;

const INTERNAL_DIR: &str = ".cache/flash/BACKUPS";
const CARD_DIR: &str = ".cache/backups";

/// Writes the next free backup to internal storage, and to the card when `card` is set.
/// Returns the status line shown in Settings.
pub fn export(settings: &Settings, passphrase: &[u8], card: bool) -> Result<String, String> {
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    random_into(&mut salt).map_err(|e| format!("Could not read random bytes: {e}"))?;
    random_into(&mut nonce).map_err(|e| format!("Could not read random bytes: {e}"))?;

    let blob = export_settings(passphrase, settings, DEFAULT_ITERATIONS, &salt, &nonce)
        .map_err(message)?;

    let mut taken = list_names(INTERNAL_DIR)?;
    if card {
        taken.extend(list_names(CARD_DIR).unwrap_or_default());
    }
    let next = highest_backup_index(taken.iter().map(String::as_str))
        .checked_add(1)
        .ok_or_else(|| "No free backup numbers left. Remove old backups.".to_string())?;
    let name = backup_file_name(next)
        .ok_or_else(|| "No free backup numbers left. Remove old backups.".to_string())?;

    // Internal copy first; it must verify before anything is reported as saved.
    write_verified(INTERNAL_DIR, &name, &blob)
        .map_err(|e| format!("Internal storage: {e}"))?;

    if card {
        return Ok(match write_verified(CARD_DIR, &name, &blob) {
            Ok(()) => format!("Backup saved as {name}."),
            Err(e) => format!(
                "Backup saved as {name} in internal storage. microSD copy failed: {e}"
            ),
        });
    }
    Ok(format!("Backup saved as {name}."))
}

/// Decrypts the newest backup (internal or card) and returns its name with the settings.
pub fn import(passphrase: &[u8], card: bool) -> Result<(String, Settings), String> {
    let mut candidates: Vec<(u32, u8, String, &'static str)> = Vec::new();
    for name in list_names(INTERNAL_DIR)? {
        if let Some(index) = parse_backup_index(&name) {
            candidates.push((index, 0, name, INTERNAL_DIR));
        }
    }
    if card {
        for name in list_names(CARD_DIR).unwrap_or_default() {
            if let Some(index) = parse_backup_index(&name) {
                candidates.push((index, 1, name, CARD_DIR));
            }
        }
    }
    // Newest first; internal (rank 0) wins a tie.
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));

    let mut last_err: Option<String> = None;
    for (_, _, name, dir) in candidates {
        let path = Path::new(dir).join(&name);
        let len = match fs::metadata(&path) {
            Ok(m) => m.len() as usize,
            Err(e) => {
                last_err = Some(io_message(e));
                continue;
            }
        };
        if len > MAX_BACKUP_BYTES {
            last_err = Some("That file is too large to be a valid backup.".to_string());
            continue;
        }
        let blob = match fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                last_err = Some(io_message(e));
                continue;
            }
        };
        match import_settings(passphrase, &blob) {
            Ok(settings) => return Ok((name, settings)),
            Err(e @ (BackupError::AuthFailed | BackupError::NewerSettings(_))) => {
                return Err(message(e))
            }
            Err(e) => last_err = Some(message(e)),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        "No backup found in internal storage or on the microSD card.".to_string()
    }))
}

/// Writes `blob` as `dir/name` via a temp file, then reads it back and compares.
fn write_verified(dir: &str, name: &str, blob: &[u8]) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(io_message)?;
    let path = Path::new(dir).join(name);
    let tmp = Path::new(dir).join(format!("{name}.tmp"));

    fs::write(&tmp, blob).map_err(io_message)?;
    fs::rename(&tmp, &path).map_err(io_message)?;

    // Same rule as the device: report success only once the bytes read back match.
    let back = fs::read(&path).map_err(io_message)?;
    if back != blob {
        let _ = fs::remove_file(&path);
        return Err("Backup did not verify on disk. Try again.".to_string());
    }
    Ok(())
}

/// Names of the files in a backup folder. A missing folder is an empty list.
fn list_names(dir: &str) -> Result<Vec<String>, String> {
    let entries = match fs::read_dir(dir) {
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
