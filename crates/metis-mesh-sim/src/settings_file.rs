//! Desktop stand-in for the device's internal-flash settings record.
//!
//! The same binary codec as the firmware (`metis_mesh_core::settings`) is written to
//! `.cache/settings.bin`, so a settings change made in the simulator round-trips exactly
//! like one made on the T-Deck. Writes go through a temp file and a rename, so a crash
//! mid-save leaves the previous file intact.

use std::fs;
use std::io;

use metis_mesh_core::settings::{Settings, SettingsError};

const SETTINGS_PATH: &str = ".cache/settings.bin";
const SETTINGS_TMP: &str = ".cache/settings.bin.tmp";

/// `Ok(None)` when no file exists yet (first run).
pub fn load() -> Result<Option<Settings>, LoadError> {
    match fs::read(SETTINGS_PATH) {
        Ok(bytes) => Settings::decode(&bytes).map(Some).map_err(LoadError::Decode),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(LoadError::Io(e)),
    }
}

pub fn save(settings: &Settings) -> io::Result<()> {
    fs::create_dir_all(".cache")?;
    fs::write(SETTINGS_TMP, settings.encode())?;
    fs::rename(SETTINGS_TMP, SETTINGS_PATH)
}

#[derive(Debug)]
pub enum LoadError {
    Io(io::Error),
    Decode(SettingsError),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Io(e) => write!(f, "I/O error: {e}"),
            LoadError::Decode(e) => write!(f, "record rejected: {e:?}"),
        }
    }
}
