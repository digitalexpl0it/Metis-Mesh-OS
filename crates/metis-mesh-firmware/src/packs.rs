//! Discovers, imports, and loads external Language Packs (`.lpk`), Theme Packs (`.the`/`.theme`),
//! and wallpaper PNGs from internal LittleFS (`/flash/LANG|THEMES|WPAPER/`) with automatic
//! caching from microSD (`/LANG/`, `/THEMES/`, `/wpaper/`) on mount.
//!
//! All I/O and decode errors are logged and fall back cleanly to built-in English /
//! built-in OS theme so a corrupt or missing pack never blocks boot or panics.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use esp_println::println;
use metis_mesh_core::lang_pack::{self, LangPack};
use metis_mesh_core::mapp;
use metis_mesh_core::theme_pack::{self, ThemePack};
use metis_mesh_core::wallpaper;

use crate::flash_fs::FlashFs;
use crate::sd::SdService;
use crate::storage::{
    clear_emoji_pack_flash, peek_emoji_pack_flash, save_emoji_pack_flash, InternalFlash,
};

pub const LANG_DIR: &str = "LANG";
pub const THEME_DIR: &str = "THEMES";
pub const WPAPER_FLASH_DIR: &str = wallpaper::FLASH_DIR;
pub const WPAPER_SD_DIR: &str = wallpaper::SD_DIR;
/// LittleFS version sidecar for the FlashBlob-backed emoji pack (`/flash/EMOJI.VER`).
pub const EMOJI_VER_FILE: &str = "EMOJI.VER";
/// Canonical Market / SD emoji pack filename (FAT 8.3).
pub const EMOJI_PACK_FILENAME: &str = "EMOJI.PAC";
/// Optional SD mirror directory (matches the `EMOJI/` path `SdService::load_emoji_pack` scans).
pub const EMOJI_SD_DIR: &str = "EMOJI";

/// Built-in starter packs (about 4 KB total) compiled into the firmware. [`seed_builtin_packs`]
/// writes them to `/flash` at boot, so a fresh device has them without a microSD card.
const BUILTIN_PACKS: &[(&str, &str, &[u8])] = &[
    (LANG_DIR, "ES.LPK", include_bytes!("../assets/packs/LANG/ES.LPK")),
    (LANG_DIR, "DE.LPK", include_bytes!("../assets/packs/LANG/DE.LPK")),
    (LANG_DIR, "FR.LPK", include_bytes!("../assets/packs/LANG/FR.LPK")),
    (THEME_DIR, "CYAN.THE", include_bytes!("../assets/packs/THEMES/CYAN.THE")),
    (THEME_DIR, "AMBER.THE", include_bytes!("../assets/packs/THEMES/AMBER.THE")),
    (THEME_DIR, "DAYLIGHT.THE", include_bytes!("../assets/packs/THEMES/DAYLIGHT.THE")),
    (THEME_DIR, "HICON.THE", include_bytes!("../assets/packs/THEMES/HICON.THE")),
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

/// Imports valid `.lpk`, `.the`/`.theme`, and wallpaper `.PNG` files from microSD into
/// internal LittleFS. Internal storage stays the source of truth: an SD file only fills a
/// name that is not already in `/flash`. Returns `(lang, theme, wallpaper)` import counts.
pub fn import_from_sd(sd: &mut SdService<'_, '_>, fs: &mut FlashFs) -> (usize, usize, usize) {
    let mut lang_count = 0usize;
    let mut theme_count = 0usize;
    let mut wallpaper_count = 0usize;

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

    if let Ok(files) = sd.list_dir(WPAPER_SD_DIR) {
        for f in files {
            if f.size == 0 || f.size as usize > wallpaper::MAX_WALLPAPER_BYTES {
                continue;
            }
            if !has_ext_ignore_case(&f.name, ".png") {
                continue;
            }
            let filename = f.name.to_ascii_uppercase();
            let dst = format!("{WPAPER_FLASH_DIR}/{filename}");
            if matches!(fs.read(&dst), Ok(Some(_))) {
                continue;
            }
            let sd_path = format!("{WPAPER_SD_DIR}/{}", f.name);
            let Ok(Some(raw)) = sd.read_file(&sd_path) else {
                continue;
            };
            match wallpaper::validate_wallpaper_png(&raw) {
                Ok(()) => {
                    let _ = fs.mkdir(WPAPER_FLASH_DIR);
                    match fs.write(&dst, &raw) {
                        Ok(()) => {
                            println!(
                                "packs: imported wallpaper '{filename}' from SD -> /flash/{dst} ({} B)",
                                raw.len()
                            );
                            wallpaper_count += 1;
                        }
                        Err(e) => println!("packs: failed caching {dst} ({e:?})"),
                    }
                }
                Err(e) => println!("packs: skipping invalid SD wallpaper {sd_path} ({e})"),
            }
        }
    }

    (lang_count, theme_count, wallpaper_count)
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
                if pack.name.is_empty() {
                    continue;
                }
                if !out.iter().any(|n| n == &pack.name) {
                    out.push(pack.name);
                }
            }
        }
    }
    metis_mesh_core::small_sort::insertion_sort_by(&mut out, |a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));
    out
}

/// Loads a `.lpk` language pack matching `target` (by display name, language code, or filename).
/// Returns `None` for `"English (US)"` or when no valid matching pack is found.
pub fn load_lang_pack(fs: &mut FlashFs, target: &str) -> Option<LangPack> {
    if target.is_empty() || target.eq_ignore_ascii_case("English (US)") {
        return None;
    }
    let target_fold = fold_lang_key(target);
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
                    // Settings may still store pre-fold names like "Español".
                    || fold_lang_key(&pack.name) == target_fold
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

/// ASCII-fold a language key so "Español" matches pack name "Espanol".
fn fold_lang_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let mapped = match ch {
            'À'..='Å' | 'à'..='å' => Some('a'),
            'Ç' | 'ç' => Some('c'),
            'È'..='Ë' | 'è'..='ë' => Some('e'),
            'Ì'..='Ï' | 'ì'..='ï' => Some('i'),
            'Ñ' | 'ñ' => Some('n'),
            'Ò'..='Ö' | 'ò'..='ö' => Some('o'),
            'Ù'..='Ü' | 'ù'..='ü' => Some('u'),
            'Ý' | 'Ÿ' | 'ý' | 'ÿ' => Some('y'),
            c if c.is_ascii_alphanumeric() => Some(c.to_ascii_lowercase()),
            c if c.is_ascii_whitespace() || c == '-' || c == '_' || c == '(' || c == ')' => {
                Some(c)
            }
            _ => None,
        };
        if let Some(c) = mapped {
            out.push(c);
        }
    }
    out
}

/// Where an installed theme came from (drives the card's source tag).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeSource {
    Builtin,
    Market,
    User,
}

impl ThemeSource {
    pub fn label(self) -> &'static str {
        match self {
            ThemeSource::Builtin => "Built-in",
            ThemeSource::Market => "Market",
            ThemeSource::User => "Mine",
        }
    }
}

/// One decoded theme available on the device.
#[derive(Clone, Debug)]
pub struct ThemeEntry {
    pub file: String,
    pub source: ThemeSource,
    pub pack: ThemePack,
}

/// Filename stem prefix for themes saved on the device ("Save as theme").
const USER_THEME_PREFIX: &str = "USR";
/// Cap on saved user themes (each ~180 B on LittleFS).
const MAX_USER_THEMES: usize = 24;

fn builtin_theme_rank(file: &str) -> Option<usize> {
    BUILTIN_PACKS
        .iter()
        .filter(|(dir, _, _)| *dir == THEME_DIR)
        .position(|(_, f, _)| f.eq_ignore_ascii_case(file))
}

fn is_user_theme_file(file: &str) -> bool {
    let stem = strip_ext(file);
    stem.len() > USER_THEME_PREFIX.len()
        && stem[..USER_THEME_PREFIX.len()].eq_ignore_ascii_case(USER_THEME_PREFIX)
        && stem[USER_THEME_PREFIX.len()..].bytes().all(|b| b.is_ascii_digit())
}

/// Decodes every valid `.the`/`.theme` in `/flash/THEMES/`: built-ins first (seed order),
/// then Market themes, then the user's own, each group alphabetical. Duplicate names keep the
/// first. Corrupt files are logged and skipped.
pub fn list_theme_entries(fs: &mut FlashFs) -> Vec<ThemeEntry> {
    let mut out: Vec<ThemeEntry> = Vec::new();
    let Ok(entries) = fs.list(THEME_DIR) else {
        return out;
    };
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
            Ok(pack) if !pack.name.trim().is_empty() => {
                let source = if builtin_theme_rank(&e.name).is_some() {
                    ThemeSource::Builtin
                } else if is_user_theme_file(&e.name) {
                    ThemeSource::User
                } else {
                    ThemeSource::Market
                };
                out.push(ThemeEntry {
                    file: e.name,
                    source,
                    pack,
                });
            }
            Ok(_) => println!("packs: theme pack {path} has no name (skipped)"),
            Err(err) => println!("packs: invalid theme pack {path} ({err:?})"),
        }
    }
    // Insertion sort: the list is a handful of entries and this avoids a generic sort
    // instantiation in flash.
    let key = |t: &ThemeEntry| match t.source {
        ThemeSource::Builtin => (0usize, builtin_theme_rank(&t.file).unwrap_or(0)),
        ThemeSource::Market => (1, 0),
        ThemeSource::User => (2, 0),
    };
    let before = |a: &ThemeEntry, b: &ThemeEntry| {
        (key(a), a.pack.name.to_ascii_lowercase()) < (key(b), b.pack.name.to_ascii_lowercase())
    };
    for i in 1..out.len() {
        let mut j = i;
        while j > 0 && before(&out[j], &out[j - 1]) {
            out.swap(j, j - 1);
            j -= 1;
        }
    }
    let mut seen: Vec<String> = Vec::new();
    out.retain(|t| {
        let lower = t.pack.name.to_ascii_lowercase();
        if seen.contains(&lower) {
            false
        } else {
            seen.push(lower);
            true
        }
    });
    out
}

/// Writes a user theme to `/flash/THEMES/USRn.THE` (power-cut safe: temp file + rename).
/// A saved theme with the same name is replaced in place. Returns the filename.
pub fn save_user_theme(fs: &mut FlashFs, pack: &ThemePack) -> Result<String, String> {
    let existing = list_theme_entries(fs);
    if existing
        .iter()
        .any(|t| t.source != ThemeSource::User && t.pack.name.eq_ignore_ascii_case(&pack.name))
    {
        return Err(format!("\"{}\" is already a theme name", pack.name));
    }
    let file = match existing
        .iter()
        .find(|t| t.source == ThemeSource::User && t.pack.name.eq_ignore_ascii_case(&pack.name))
    {
        Some(t) => t.file.clone(),
        None => {
            let users = existing.iter().filter(|t| t.source == ThemeSource::User).count();
            if users >= MAX_USER_THEMES {
                return Err(format!("Theme limit reached ({MAX_USER_THEMES})"));
            }
            // Includes corrupt files the catalog skipped, so they are never overwritten blindly.
            let on_disk: Vec<String> = fs
                .list(THEME_DIR)
                .map(|v| v.into_iter().map(|e| e.name.to_ascii_uppercase()).collect())
                .unwrap_or_default();
            let n = (1..=99usize)
                .find(|n| !on_disk.contains(&format!("{USER_THEME_PREFIX}{n}.THE")))
                .ok_or_else(|| String::from("No free theme slot"))?;
            format!("{USER_THEME_PREFIX}{n}.THE")
        }
    };
    let raw = theme_pack::encode(pack);
    let _ = fs.mkdir(THEME_DIR);
    let tmp = format!("{THEME_DIR}/SAVE.TMP");
    fs.write(&tmp, &raw)
        .map_err(|e| format!("Flash write failed: {e:?}"))?;
    let dst = format!("{THEME_DIR}/{file}");
    let _ = fs.remove(&dst);
    fs.rename(&tmp, &dst)
        .map_err(|e| format!("Flash commit failed: {e:?}"))?;
    Ok(file)
}

/// Kind of a Market / flash pack install.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackKind {
    Lang,
    Theme,
    Wallpaper,
    Emoji,
}

/// A language or theme pack already present under `/flash`.
#[derive(Clone, Debug)]
pub struct InstalledPack {
    pub filename: String,
    #[allow(dead_code)]
    pub kind: PackKind,
    /// Catalog version from the sibling `.VER` sidecar (empty when unknown).
    pub version: String,
    #[allow(dead_code)]
    pub display_name: String,
}

/// True when `file` looks like a Market language/theme/wallpaper/emoji path (not a `.MAP`).
pub fn is_pack_download(file: &str) -> bool {
    let base = file.rsplit('/').next().unwrap_or(file);
    has_ext_ignore_case(base, ".lpk")
        || has_ext_ignore_case(base, ".the")
        || has_ext_ignore_case(base, ".theme")
        || has_ext_ignore_case(base, ".png")
        || has_ext_ignore_case(base, ".pac")
        || has_ext_ignore_case(base, ".pck")
        || base.eq_ignore_ascii_case("emoji.pack")
}

/// Lists valid packs on flash with optional Market `.VER` sidecars for version gates.
pub fn scan_installed_packs(fs: &mut FlashFs) -> Vec<InstalledPack> {
    let mut out = Vec::new();
    scan_pack_dir(fs, LANG_DIR, PackKind::Lang, &mut out);
    scan_pack_dir(fs, THEME_DIR, PackKind::Theme, &mut out);
    scan_pack_dir(fs, WPAPER_FLASH_DIR, PackKind::Wallpaper, &mut out);
    out
}

/// Lists installed packs plus the FlashBlob emoji cache when present (via `/flash/EMOJI.VER`
/// and/or a valid blob peek).
pub fn scan_installed_packs_with_emoji(
    fs: &mut FlashFs,
    kv: &mut InternalFlash,
) -> Vec<InstalledPack> {
    let mut out = scan_installed_packs(fs);
    if peek_emoji_pack_flash(kv).is_some() {
        let version = fs
            .read(EMOJI_VER_FILE)
            .ok()
            .flatten()
            .and_then(|raw| {
                core::str::from_utf8(&raw)
                    .ok()
                    .map(|s| String::from(s.trim()))
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_default();
        out.push(InstalledPack {
            filename: String::from(EMOJI_PACK_FILENAME),
            kind: PackKind::Emoji,
            version,
            display_name: String::from("Twemoji Pack"),
        });
    }
    out
}

fn scan_pack_dir(fs: &mut FlashFs, dir: &str, kind: PackKind, out: &mut Vec<InstalledPack>) {
    let Ok(entries) = fs.list(dir) else {
        return;
    };
    for e in entries {
        if e.is_dir {
            continue;
        }
        let ok = match kind {
            PackKind::Lang => has_ext_ignore_case(&e.name, ".lpk"),
            PackKind::Theme => is_theme_ext(&e.name),
            PackKind::Wallpaper => has_ext_ignore_case(&e.name, ".png"),
            PackKind::Emoji => false, // scanned via FlashBlob, not LittleFS dir
        };
        if !ok {
            continue;
        }
        let path = format!("{dir}/{}", e.name);
        // Wallpapers were fully validated on install; only their header is checked here.
        let read = if matches!(kind, PackKind::Wallpaper) {
            fs.read_prefix(&path, wallpaper::WALLPAPER_HEADER_BYTES)
        } else {
            fs.read(&path)
        };
        let Ok(Some(raw)) = read else {
            continue;
        };
        let display_name = match kind {
            PackKind::Lang => match lang_pack::decode(&raw) {
                Ok(p) => p.name,
                Err(_) => continue,
            },
            PackKind::Theme => match theme_pack::decode(&raw) {
                Ok(p) => p.name,
                Err(_) => continue,
            },
            PackKind::Wallpaper => {
                if wallpaper::check_wallpaper_header(&raw, e.size as usize).is_err() {
                    continue;
                }
                wallpaper::pretty_label(&e.name)
            }
            PackKind::Emoji => continue,
        };
        let version = read_ver_sidecar(fs, dir, &e.name).unwrap_or_default();
        out.push(InstalledPack {
            filename: e.name,
            kind,
            version,
            display_name,
        });
    }
}

/// Decodes a Market download and writes it under `/flash/LANG`, `/flash/THEMES`, or `/flash/WPAPER`.
/// Refuses to replace an existing flash pack unless `catalog_version` is strictly newer
/// than the sibling `.VER` (missing `.VER` is treated as `0.0.0`). Optionally mirrors to SD.
///
/// Emoji packs must use [`install_downloaded_emoji`] (FlashBlob, not LittleFS).
pub fn install_downloaded_pack(
    file: &str,
    raw: &[u8],
    kind: PackKind,
    catalog_version: &str,
    save_to_sd: bool,
    fs: &mut FlashFs,
    mut sd: Option<&mut SdService<'_, '_>>,
) -> Result<String, String> {
    if matches!(kind, PackKind::Emoji) {
        return Err(String::from(
            "Emoji packs install via FlashBlob — use install_downloaded_emoji",
        ));
    }
    let filename = pack_flash_filename(file, kind)?;
    let (dir, display, sd_dir) = match kind {
        PackKind::Lang => {
            if raw.len() > lang_pack::MAX_PACK_BYTES {
                return Err(String::from("Language pack too large"));
            }
            let pack = lang_pack::decode(raw).map_err(|e| format!("Invalid .LPK ({e:?})"))?;
            (LANG_DIR, pack.name, LANG_DIR)
        }
        PackKind::Theme => {
            if raw.len() > theme_pack::MAX_PACK_BYTES {
                return Err(String::from("Theme pack too large"));
            }
            let pack = theme_pack::decode(raw).map_err(|e| format!("Invalid .THE ({e:?})"))?;
            (THEME_DIR, pack.name, THEME_DIR)
        }
        PackKind::Wallpaper => {
            wallpaper::validate_wallpaper_png(raw)
                .map_err(|e| format!("Invalid wallpaper PNG ({e})"))?;
            let label = wallpaper::pretty_label(&filename);
            (WPAPER_FLASH_DIR, label, WPAPER_SD_DIR)
        }
        PackKind::Emoji => unreachable!(),
    };

    let dst = format!("{dir}/{filename}");
    if matches!(fs.read(&dst), Ok(Some(_))) {
        let have = read_ver_sidecar(fs, dir, &filename).unwrap_or_else(|| String::from("0.0.0"));
        if !mapp::version_is_newer(&have, catalog_version) {
            return Err(format!("{display} is already up to date ({have})"));
        }
    }

    let _ = fs.mkdir(dir);
    let tmp = format!("{dir}/INSTALL.TMP");
    fs.write(&tmp, raw)
        .map_err(|e| format!("Flash write failed: {e:?}"))?;
    let _ = fs.remove(&dst);
    fs.rename(&tmp, &dst)
        .map_err(|e| format!("Flash commit failed: {e:?}"))?;
    write_ver_sidecar(fs, dir, &filename, catalog_version);
    if matches!(kind, PackKind::Wallpaper) {
        crate::wallpapers::forget_thumb(&filename, fs);
    }

    if save_to_sd {
        if let Some(sd) = sd.as_deref_mut() {
            if sd.is_mounted() {
                let sd_path = format!("{sd_dir}/{filename}");
                if let Err(e) = sd.write_file(&sd_path, raw) {
                    println!("packs: SD mirror of {sd_path} failed ({e:?})");
                }
            }
        }
    }

    let where_ = if save_to_sd
        && sd.as_ref().is_some_and(|s| s.is_mounted())
    {
        "Flash (+ SD mirror)"
    } else {
        "Flash"
    };
    Ok(format!("Installed {display} to {where_}"))
}

/// Validates and caches a Market `emoji.pack` into the internal FlashBlob slot, writes
/// `/flash/EMOJI.VER`, optionally mirrors to SD `/emoji/emoji.pack`, and returns the
/// decoded pack for immediate PSRAM activation.
pub fn install_downloaded_emoji(
    raw: &[u8],
    catalog_version: &str,
    save_to_sd: bool,
    fs: &mut FlashFs,
    kv: &mut InternalFlash,
    mut sd: Option<&mut SdService<'_, '_>>,
) -> Result<(String, metis_mesh_core::emoji_pack::EmojiPack), String> {
    if raw.len() > metis_mesh_core::emoji_pack::MAX_PACK_BYTES {
        return Err(String::from("Emoji pack too large"));
    }
    let pack = metis_mesh_core::emoji_pack::EmojiPack::from_bytes(raw.to_vec())
        .map_err(|e| format!("Invalid emoji.pack ({e:?})"))?;

    if peek_emoji_pack_flash(kv).is_some() {
        let have = fs
            .read(EMOJI_VER_FILE)
            .ok()
            .flatten()
            .and_then(|b| {
                core::str::from_utf8(&b)
                    .ok()
                    .map(|s| String::from(s.trim()))
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| String::from("0.0.0"));
        if !mapp::version_is_newer(&have, catalog_version) {
            return Err(format!("Twemoji Pack is already up to date ({have})"));
        }
    }

    save_emoji_pack_flash(kv, pack.as_bytes())
        .map_err(|e| format!("Emoji flash save failed: {e:?}"))?;
    let _ = fs.write(EMOJI_VER_FILE, catalog_version.as_bytes());

    if save_to_sd {
        if let Some(sd) = sd.as_deref_mut() {
            if sd.is_mounted() {
                let sd_path = format!("{EMOJI_SD_DIR}/{EMOJI_PACK_FILENAME}");
                if let Err(e) = sd.write_file(&sd_path, pack.as_bytes()) {
                    println!("packs: SD mirror of {sd_path} failed ({e:?})");
                }
            }
        }
    }

    let where_ = if save_to_sd && sd.as_ref().is_some_and(|s| s.is_mounted()) {
        "Flash (+ SD mirror)"
    } else {
        "Flash"
    };
    Ok((
        format!(
            "Installed Twemoji Pack ({} glyphs) to {where_}",
            pack.glyph_count()
        ),
        pack,
    ))
}

/// Clears the FlashBlob emoji cache + `/flash/EMOJI.VER` (and optional SD mirror).
pub fn remove_emoji_pack(
    fs: &mut FlashFs,
    kv: &mut InternalFlash,
    mut sd: Option<&mut SdService<'_, '_>>,
) -> Result<String, String> {
    clear_emoji_pack_flash(kv).map_err(|e| format!("Emoji flash clear failed: {e:?}"))?;
    let _ = fs.remove(EMOJI_VER_FILE);
    if let Some(sd) = sd.as_deref_mut() {
        if sd.is_mounted() {
            let _ = sd.remove_file(&format!("{EMOJI_SD_DIR}/{EMOJI_PACK_FILENAME}"));
        }
    }
    Ok(String::from("Removed Twemoji Pack — using built-in emojis"))
}

/// Resolves catalog `kind` string to [`PackKind`].
pub fn pack_kind_from_catalog(kind: &str) -> Option<PackKind> {
    if kind.eq_ignore_ascii_case("lang") {
        Some(PackKind::Lang)
    } else if kind.eq_ignore_ascii_case("theme") {
        Some(PackKind::Theme)
    } else if kind.eq_ignore_ascii_case("wallpaper") {
        Some(PackKind::Wallpaper)
    } else if kind.eq_ignore_ascii_case("emoji") {
        Some(PackKind::Emoji)
    } else {
        None
    }
}

/// Infers pack kind from a download path when catalog lookup is unavailable.
pub fn pack_kind_from_file(file: &str) -> Option<PackKind> {
    let base = file.rsplit('/').next().unwrap_or(file);
    if has_ext_ignore_case(base, ".lpk") {
        Some(PackKind::Lang)
    } else if is_theme_ext(base) {
        Some(PackKind::Theme)
    } else if has_ext_ignore_case(base, ".png") {
        Some(PackKind::Wallpaper)
    } else if has_ext_ignore_case(base, ".pac")
        || has_ext_ignore_case(base, ".pck")
        || base.eq_ignore_ascii_case("emoji.pack")
    {
        Some(PackKind::Emoji)
    } else {
        None
    }
}

fn pack_flash_filename(file: &str, kind: PackKind) -> Result<String, String> {
    let base = file.rsplit('/').next().unwrap_or(file).trim();
    if base.is_empty() || base.contains("..") || base.contains('/') {
        return Err(String::from("Invalid pack filename"));
    }
    let upper = base.to_ascii_uppercase();
    let ok = match kind {
        PackKind::Lang => has_ext_ignore_case(&upper, ".lpk"),
        PackKind::Theme => is_theme_ext(&upper),
        PackKind::Wallpaper => has_ext_ignore_case(&upper, ".png"),
        PackKind::Emoji => {
            has_ext_ignore_case(&upper, ".pac")
                || has_ext_ignore_case(&upper, ".pck")
                || upper == "EMOJI.PACK"
        }
    };
    if !ok {
        return Err(String::from("Pack filename extension mismatch"));
    }
    // Keep 8.3-friendly stems (FAT32 / LittleFS sideload parity).
    let stem = strip_ext(&upper);
    if stem.is_empty() || stem.len() > 8 {
        return Err(String::from("Pack stem must be 1–8 characters"));
    }
    let ext = match kind {
        PackKind::Lang => "LPK",
        PackKind::Theme => "THE",
        PackKind::Wallpaper => "PNG",
        PackKind::Emoji => "PAC",
    };
    Ok(format!("{stem}.{ext}"))
}

fn ver_sidecar_name(filename: &str) -> String {
    format!("{}.VER", strip_ext(filename))
}

fn read_ver_sidecar(fs: &mut FlashFs, dir: &str, filename: &str) -> Option<String> {
    let path = format!("{dir}/{}", ver_sidecar_name(filename));
    let raw = fs.read(&path).ok().flatten()?;
    let s = core::str::from_utf8(&raw).ok()?.trim();
    if s.is_empty() {
        None
    } else {
        Some(String::from(s))
    }
}

fn write_ver_sidecar(fs: &mut FlashFs, dir: &str, filename: &str, version: &str) {
    if version.is_empty() {
        return;
    }
    let path = format!("{dir}/{}", ver_sidecar_name(filename));
    let _ = fs.write(&path, version.as_bytes());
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
