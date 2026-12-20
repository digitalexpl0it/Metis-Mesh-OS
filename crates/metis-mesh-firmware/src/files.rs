//! Files app back end: one browser over internal storage (`/flash`, LittleFS) and the microSD
//! card (`/sd`, FAT32).
//!
//! Paths are app paths: `/flash`, `/flash/DATA/BATTA.LOG`, `/sd/BACKUPS`, and so on. The first
//! segment picks the volume, the rest is relative to that volume's root. Every operation returns
//! a short message the UI can show as a toast.
//!
//! Limits of the card backend (FAT32 via `embedded-sdmmc`): folders cannot be renamed or deleted
//! on the card yet, and renames are copy-then-delete. Internal storage supports all of these.

use alloc::{format, string::String, vec::Vec};

use crate::flash_fs::{FlashFs, FsError};
use crate::sd::{SdError, SdService};

/// Which volume an app path points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Volume {
    Flash,
    Card,
}

/// One row in the Files list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub name: String,
    pub is_dir: bool,
    pub size: u32,
}

/// Root path of a volume.
pub fn root_of(volume: Volume) -> &'static str {
    match volume {
        Volume::Flash => "/flash",
        Volume::Card => "/sd",
    }
}

/// Splits an app path into its volume and the volume-relative part (no leading slash).
/// Returns `None` for paths outside `/flash` and `/sd`.
pub fn split(path: &str) -> Option<(Volume, &str)> {
    let trimmed = path.trim().trim_end_matches('/');
    let (volume, rest) = if let Some(rest) = trimmed.strip_prefix("/flash") {
        (Volume::Flash, rest)
    } else if let Some(rest) = trimmed.strip_prefix("/sd") {
        (Volume::Card, rest)
    } else {
        return None;
    };
    // `/sdx` is not the card root.
    if !rest.is_empty() && !rest.starts_with('/') {
        return None;
    }
    Some((volume, rest.trim_start_matches('/')))
}

/// Path of `name` inside the folder `dir`.
pub fn join(dir: &str, name: &str) -> String {
    format!("{}/{}", dir.trim_end_matches('/'), name)
}

/// Path of the folder above `path`. The volume root is its own parent.
pub fn parent(path: &str) -> String {
    match split(path) {
        Some((volume, rel)) => match rel.rsplit_once('/') {
            Some((up, _)) => format!("{}/{}", root_of(volume), up),
            None => String::from(root_of(volume)),
        },
        None => String::from("/flash"),
    }
}

/// Lists a folder. A missing folder is shown as empty, so quick folders work before the first
/// backup or log exists.
pub fn list(
    path: &str,
    flash: &mut FlashFs,
    card: Option<&mut SdService<'_, '_>>,
) -> Result<Vec<Listed>, String> {
    let (volume, rel) = split(path).ok_or_else(|| String::from("Unknown location"))?;
    match volume {
        Volume::Flash => {
            let dir = if rel.is_empty() {
                String::from("/")
            } else {
                format!("/{rel}")
            };
            match flash.list(&dir) {
                Ok(entries) => Ok(entries
                    .into_iter()
                    .map(|e| Listed {
                        name: e.name,
                        is_dir: e.is_dir,
                        size: e.size,
                    })
                    .collect()),
                Err(FsError::NotFound) => Ok(Vec::new()),
                Err(e) => Err(flash_message(e)),
            }
        }
        Volume::Card => {
            let sd = card.ok_or_else(|| String::from("No microSD card inserted"))?;
            if !sd.is_mounted() {
                return Err(String::from("No microSD card inserted"));
            }
            match sd.list_entries(rel) {
                Ok(entries) => Ok(entries
                    .into_iter()
                    .map(|e| Listed {
                        name: e.name,
                        is_dir: e.is_dir,
                        size: e.size,
                    })
                    .collect()),
                Err(SdError::NotFound) => Ok(Vec::new()),
                Err(e) => Err(card_message(e)),
            }
        }
    }
}

/// Renames `old` to `new` inside `dir`.
pub fn rename(
    dir: &str,
    old: &str,
    new: &str,
    is_dir: bool,
    flash: &mut FlashFs,
    card: Option<&mut SdService<'_, '_>>,
) -> Result<(), String> {
    let new = validate_name(new)?;
    if new == old {
        return Ok(());
    }
    crate::apps::request_market_rescan();
    let (volume, rel) = split(dir).ok_or_else(|| String::from("Unknown location"))?;
    match volume {
        Volume::Flash => flash
            .rename(&join(dir, old), &join(dir, new))
            .map_err(flash_message),
        Volume::Card => {
            if is_dir {
                return Err(String::from(
                    "Folders can't be renamed on the microSD card yet. Rename them on a computer.",
                ));
            }
            let sd = card.ok_or_else(|| String::from("No microSD card inserted"))?;
            sd.rename_file(&card_rel(rel, old), &card_rel(rel, new))
                .map_err(card_message)
        }
    }
}

/// Deletes `name` inside `dir`. Folders on internal storage are deleted with their contents.
pub fn delete(
    dir: &str,
    name: &str,
    is_dir: bool,
    flash: &mut FlashFs,
    card: Option<&mut SdService<'_, '_>>,
) -> Result<(), String> {
    crate::apps::request_market_rescan();
    let (volume, rel) = split(dir).ok_or_else(|| String::from("Unknown location"))?;
    match volume {
        Volume::Flash => flash.remove(&join(dir, name)).map_err(flash_message),
        Volume::Card => {
            if is_dir {
                return Err(String::from(
                    "Folders can't be deleted on the microSD card yet. Delete them on a computer.",
                ));
            }
            let sd = card.ok_or_else(|| String::from("No microSD card inserted"))?;
            sd.remove_file(&card_rel(rel, name)).map_err(card_message)
        }
    }
}

/// Formats the card as FAT32 and remounts it. Blocking; the caller shows a notice first.
pub fn format_card(card: &mut SdService<'_, '_>, serial: u32) -> Result<(), String> {
    crate::apps::request_market_rescan();
    card.format_card(serial).map_err(card_message)?;
    if card.is_mounted() {
        Ok(())
    } else {
        Err(String::from("The card formatted but did not remount. Reinsert it and try again."))
    }
}

/// Erases internal storage and creates empty `DATA` and `BACKUPS` folders. Destroys every file
/// on `/flash`, including battery history and backups. Works on a damaged volume, which is the
/// point: it is the only way to recover one. The caller records the marker afterwards.
pub fn format_flash(flash: &mut FlashFs) -> Result<(), String> {
    crate::apps::request_market_rescan();
    flash.reformat().map_err(|e| match e {
        FsError::Mount => String::from("Internal storage could not be formatted. Try again."),
        other => flash_message(other),
    })
}

/// Used, free, and total bytes on internal storage. `None` when the volume is unavailable.
pub fn flash_usage(flash: &mut FlashFs) -> Option<(u64, u64, u64)> {
    let total = flash.total_bytes();
    let free = flash.free_bytes().ok()?.min(total);
    Some((total - free, free, total))
}

/// A name the user typed for a file or folder. Rejects separators and control characters.
fn validate_name(raw: &str) -> Result<&str, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(String::from("Name can't be empty"));
    }
    if name == "." || name == ".." || name.contains('/') || name.chars().any(|c| c.is_control()) {
        return Err(String::from("That name isn't allowed"));
    }
    Ok(name)
}

/// Card-relative path of `name` inside the volume-relative folder `rel`.
fn card_rel(rel: &str, name: &str) -> String {
    if rel.is_empty() {
        String::from(name)
    } else {
        format!("{rel}/{name}")
    }
}

fn flash_message(e: FsError) -> String {
    match e {
        FsError::NotFound => String::from("Not found."),
        FsError::AlreadyExists => String::from("An item with that name already exists."),
        FsError::NoSpace => String::from("Internal storage is full."),
        FsError::Invalid => String::from("That name isn't valid for internal storage."),
        FsError::Mount | FsError::Corrupt | FsError::Io => {
            String::from("Internal storage error. Try again.")
        }
    }
}

fn card_message(e: SdError) -> String {
    match e {
        SdError::NoCard => String::from("No microSD card inserted."),
        SdError::NotFound => String::from("Not found."),
        SdError::Exists => String::from("An item with that name already exists."),
        SdError::Full => String::from("The microSD card is full."),
        SdError::BadPath => String::from("Card names must be 8.3 (up to 8 letters, a dot, 3 letters)."),
        SdError::Format => String::from("The card is not FAT32. Format it from the Files app."),
        SdError::Card | SdError::Busy | SdError::Io | SdError::Fs => {
            String::from("microSD card error. Try again.")
        }
    }
}
