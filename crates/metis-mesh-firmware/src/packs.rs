//! Discovers, imports, and loads external Language Packs (`.lpk`) and Theme Packs (`.the`/`.theme`)
//! from internal LittleFS (`/flash/LANG/` and `/flash/THEMES/`) with automatic caching from
//! microSD (`/LANG/` and `/THEMES/`) on mount.
//!
//! All I/O and decode errors are logged and fall back cleanly to built-in English /
//! built-in OS theme so a corrupt or missing pack never blocks boot or panics.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use esp_println::println;
use metis_mesh_core::lang_pack::{self, LangPack};
use metis_mesh_core::theme_pack::{self, ThemePack};

use crate::flash_fs::FlashFs;
use crate::sd::SdService;

pub const LANG_DIR: &str = "LANG";
pub const THEME_DIR: &str = "THEMES";

/// Built-in starter packs (about 4 KB total) compiled into the firmware. [`seed_builtin_packs`]
/// writes them to `/flash` at boot, so a fresh device has them without a microSD card.
const BUILTIN_PACKS: &[(&str, &str, &[u8])] = &[
    (LANG_DIR, "ES.LPK", include_bytes!("../assets/packs/LANG/ES.LPK")),
    (LANG_DIR, "DE.LPK", include_bytes!("../assets/packs/LANG/DE.LPK")),
    (LANG_DIR, "FR.LPK", include_bytes!("../assets/packs/LANG/FR.LPK")),
    (THEME_DIR, "SOLAR.THE", include_bytes!("../assets/packs/THEMES/SOLAR.THE")),
    (THEME_DIR, "NORDIC.THE", include_bytes!("../assets/packs/THEMES/NORDIC.THE")),
    (THEME_DIR, "EMERALD.THE", include_bytes!("../assets/packs/THEMES/EMERALD.THE")),
];

/// Writes the built-in packs to `/flash` when they are missing or differ from the firmware copy.
/// Unchanged files are left alone so boots do not wear flash. Returns how many files were written.
/// Internal storage is the primary source, so this runs before any SD card is looked at.
pub fn seed_builtin_packs(fs: &mut FlashFs) -> usize {
    let mut written = 0usize;
    for &(dir, file, bytes) in BUILTIN_PACKS {
        let _ = fs.mkdir(dir);
        let path = format!("{dir}/{file}");
        let current = fs.read(&path).ok().flatten();
        if current.as_deref() == Some(bytes) {
            continue;
        }
        match fs.write(&path, bytes) {
            Ok(()) => {
                written += 1;
                println!("packs: seeded built-in /flash/{path} ({} B)", bytes.len());
            }
            Err(e) => println!("packs: could not seed /flash/{path} ({e:?})"),
        }
    }
    written
}

/// Imports valid `.lpk` and `.the`/`.theme` packs from microSD (`/LANG/` and `/THEMES/`) into
/// internal LittleFS (`/flash/LANG/` and `/flash/THEMES/`). Internal storage stays the source of
/// truth: an SD file only fills a name that is not already in `/flash`, so a different SD copy
/// never replaces an installed pack. Returns `(lang_imported, theme_imported)`.
pub fn import_from_sd(sd: &mut SdService<'_, '_>, fs: &mut FlashFs) -> (usize, usize) {
    let mut lang_count = 0usize;
    let mut theme_count = 0usize;

    if let Ok(files) = sd.list_dir(LANG_DIR) {
        for f in files {
            if f.size == 0 || f.size as usize > lang_pack::MAX_PACK_BYTES {
                continue;
            }
            if !has_ext_ignore_case(&f.name, ".lpk") {
                continue;
            }
            let dst = format!("{LANG_DIR}/{}", f.name);
            if matches!(fs.read(&dst), Ok(Some(_))) {
                continue;
            }
            let sd_path = format!("{LANG_DIR}/{}", f.name);
            let Ok(Some(raw)) = sd.read_file(&sd_path) else {
                continue;
            };
            match lang_pack::decode(&raw) {
                Ok(pack) => {
                    let _ = fs.mkdir(LANG_DIR);
                    match fs.write(&dst, &raw) {
                        Ok(()) => {
                            println!(
                                "packs: imported lang pack '{}' from SD -> /flash/{} ({} B)",
                                pack.name,
                                dst,
                                raw.len()
                            );
                            lang_count += 1;
                        }
                        Err(e) => println!("packs: failed caching {dst} ({e:?})"),
                    }
                }
                Err(e) => println!("packs: skipping invalid SD lang pack {sd_path} ({e:?})"),
            }
        }
    }

    if let Ok(files) = sd.list_dir(THEME_DIR) {
        for f in files {
            if f.size == 0 || f.size as usize > theme_pack::MAX_PACK_BYTES {
                continue;
            }
            if !is_theme_ext(&f.name) {
                continue;
            }
            let dst = format!("{THEME_DIR}/{}", f.name);
            if matches!(fs.read(&dst), Ok(Some(_))) {
                continue;
            }
            let sd_path = format!("{THEME_DIR}/{}", f.name);
            let Ok(Some(raw)) = sd.read_file(&sd_path) else {
                continue;
            };
            match theme_pack::decode(&raw) {
                Ok(pack) => {
                    let _ = fs.mkdir(THEME_DIR);
                    match fs.write(&dst, &raw) {
                        Ok(()) => {
                            println!(
                                "packs: imported theme pack '{}' from SD -> /flash/{} ({} B)",
                                pack.name,
                                dst,
                                raw.len()
                            );
                            theme_count += 1;
                        }
                        Err(e) => println!("packs: failed caching {dst} ({e:?})"),
                    }
                }
                Err(e) => println!("packs: skipping invalid SD theme pack {sd_path} ({e:?})"),
            }
        }
    }

    (lang_count, theme_count)
}

/// Lists display names of valid `.lpk` language packs installed in `/flash/LANG/`.
pub fn list_lang_packs(fs: &mut FlashFs) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = fs.list(LANG_DIR) else {
        return out;
    };
    for e in entries {
        if e.is_dir || !has_ext_ignore_case(&e.name, ".lpk") {
            continue;
        }
        let path = format!("{LANG_DIR}/{}", e.name);
        if let Ok(Some(raw)) = fs.read(&path) {
            if let Ok(pack) = lang_pack::decode(&raw) {
                if !out.iter().any(|n| n == &pack.name) {
                    out.push(pack.name);
                }
            }
        }
    }
    out
}

/// Loads a `.lpk` language pack matching `target` (by display name, language code, or filename).
/// Returns `None` for `"English (US)"` or when no valid matching pack is found.
pub fn load_lang_pack(fs: &mut FlashFs, target: &str) -> Option<LangPack> {
    if target.is_empty() || target.eq_ignore_ascii_case("English (US)") {
        return None;
    }
    let entries = fs.list(LANG_DIR).ok()?;
    for e in entries {
        if e.is_dir || !has_ext_ignore_case(&e.name, ".lpk") {
            continue;
        }
        let path = format!("{LANG_DIR}/{}", e.name);
        let raw = match fs.read(&path) {
            Ok(Some(b)) => b,
            Ok(None) => continue,
            Err(err) => {
                println!("packs: read {path} failed ({err:?})");
                continue;
            }
        };
        match lang_pack::decode(&raw) {
            Ok(pack) => {
                let stem = strip_ext(&e.name);
                if pack.name.eq_ignore_ascii_case(target)
                    || pack.code.eq_ignore_ascii_case(target)
                    || stem.eq_ignore_ascii_case(target)
                {
                    return Some(pack);
                }
            }
            Err(err) => {
                println!("packs: invalid lang pack {path} ({err:?})");
            }
        }
    }
    None
}

/// Lists display names of valid `.the`/`.theme` packs installed in `/flash/THEMES/`.
pub fn list_theme_packs(fs: &mut FlashFs) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = fs.list(THEME_DIR) else {
        return out;
    };
    for e in entries {
        if e.is_dir || !is_theme_ext(&e.name) {
            continue;
        }
        let path = format!("{THEME_DIR}/{}", e.name);
        if let Ok(Some(raw)) = fs.read(&path) {
            if let Ok(pack) = theme_pack::decode(&raw) {
                if !out.iter().any(|n| n == &pack.name) {
                    out.push(pack.name);
                }
            }
        }
    }
    out
}

/// Loads a `.the`/`.theme` pack matching `target` (by pack name or filename stem).
/// Returns `None` for empty `target` (built-in theme) or when no valid matching pack is found.
pub fn load_theme_pack(fs: &mut FlashFs, target: &str) -> Option<ThemePack> {
    if target.is_empty() {
        return None;
    }
    let entries = fs.list(THEME_DIR).ok()?;
    for e in entries {
        if e.is_dir || !is_theme_ext(&e.name) {
            continue;
        }
        let path = format!("{THEME_DIR}/{}", e.name);
        let raw = match fs.read(&path) {
            Ok(Some(b)) => b,
            Ok(None) => continue,
            Err(err) => {
                println!("packs: read {path} failed ({err:?})");
                continue;
            }
        };
        match theme_pack::decode(&raw) {
            Ok(pack) => {
                let stem = strip_ext(&e.name);
                if pack.name.eq_ignore_ascii_case(target) || stem.eq_ignore_ascii_case(target) {
                    return Some(pack);
                }
            }
            Err(err) => {
                println!("packs: invalid theme pack {path} ({err:?})");
            }
        }
    }
    None
}

fn is_theme_ext(name: &str) -> bool {
    has_ext_ignore_case(name, ".the") || has_ext_ignore_case(name, ".theme")
}

fn has_ext_ignore_case(name: &str, ext: &str) -> bool {
    name.len() >= ext.len()
        && name[name.len() - ext.len()..].eq_ignore_ascii_case(ext)
}

fn strip_ext(name: &str) -> &str {
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name)
}
