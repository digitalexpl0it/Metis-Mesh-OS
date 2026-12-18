//! Simulator host for the Display & Theme pickers.
//!
//! Uses the same [`ThemeController`] as the firmware. Built-in themes are the exact `.THE`
//! files the device seeds into `/flash/THEMES` (embedded with `include_bytes!`); the repo's
//! Market themes stand in for installed Market packs; "Save as theme" writes
//! `.cache/THEMES/USRn.THE` with the same encoder the device uses.

use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

use metis_mesh_core::theme_pack::{self, ThemePack};
use metis_mesh_core::wallpaper::{self, WALLPAPER_H, WALLPAPER_W};
use metis_mesh_ui::theme_catalog::{self, ThemeController, ThemeEntryInfo, ThemeSync, WallpaperInfo};
use metis_mesh_ui::{MetisMeshWindow, ThemeSettings};
use slint::{ComponentHandle, SharedString};

/// Same files and order as the firmware's `BUILTIN_PACKS`.
const BUILTIN_THEMES: &[(&str, &[u8])] = &[
    ("CYAN.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/CYAN.THE")),
    ("AMBER.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/AMBER.THE")),
    ("DAYLIGHT.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/DAYLIGHT.THE")),
    ("HICON.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/HICON.THE")),
    ("SOLAR.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/SOLAR.THE")),
    ("NORDIC.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/NORDIC.THE")),
    ("EMERALD.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/EMERALD.THE")),
];

const USER_DIR: &str = ".cache/THEMES";
const MAX_USER_THEMES: usize = 24;

fn market_dir(kind: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../market/packs").join(kind)
}

fn is_user_file(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper
        .strip_prefix("USR")
        .and_then(|rest| rest.strip_suffix(".THE"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// `(file, pack)` for every decodable `.THE` in `dir`, alphabetical by theme name.
fn read_dir_packs(dir: &PathBuf) -> Vec<(String, ThemePack)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.to_ascii_lowercase().ends_with(".the") {
            continue;
        }
        match fs::read(e.path()).map(|raw| theme_pack::decode(&raw)) {
            Ok(Ok(pack)) if !pack.name.trim().is_empty() => out.push((name, pack)),
            Ok(Ok(_)) => eprintln!("[SIM] theme {name} has no name (skipped)"),
            Ok(Err(err)) => eprintln!("[SIM] invalid theme {name} ({err:?})"),
            Err(err) => eprintln!("[SIM] read theme {name} failed ({err})"),
        }
    }
    out.sort_by_key(|(_, p)| p.name.to_ascii_lowercase());
    out
}

fn list_themes() -> Vec<ThemeEntryInfo> {
    let mut out: Vec<ThemeEntryInfo> = Vec::new();
    let mut push = |pack: ThemePack, source: &'static str| {
        if !out.iter().any(|t| t.pack.name.eq_ignore_ascii_case(&pack.name)) {
            out.push(ThemeEntryInfo { pack, source });
        }
    };
    for (file, raw) in BUILTIN_THEMES {
        match theme_pack::decode(raw) {
            Ok(pack) => push(pack, "Built-in"),
            Err(e) => eprintln!("[SIM] built-in theme {file} invalid ({e:?})"),
        }
    }
    for (_, pack) in read_dir_packs(&market_dir("THEMES")) {
        push(pack, "Market");
    }
    for (file, pack) in read_dir_packs(&PathBuf::from(USER_DIR)) {
        if is_user_file(&file) {
            push(pack, "Mine");
        }
    }
    out
}

fn list_wallpapers() -> Vec<WallpaperInfo> {
    let Ok(rd) = fs::read_dir(market_dir("WPAPER")) else { return Vec::new() };
    let mut out: Vec<WallpaperInfo> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_ascii_uppercase())
        .filter(|n| n.ends_with(".PNG"))
        .map(|file| WallpaperInfo {
            label: wallpaper::pretty_label(&file),
            file,
        })
        .collect();
    out.sort_by_key(|w| w.label.to_ascii_lowercase());
    out
}

/// Decodes a wallpaper to RGB565 (`None` when missing or invalid).
pub fn decode_wallpaper(file: &str) -> Option<Vec<u16>> {
    let raw = fs::read(market_dir("WPAPER").join(file)).ok()?;
    match wallpaper::decode_wallpaper_rgb565(&raw) {
        Ok(img) => Some(img.rgb565),
        Err(e) => {
            eprintln!("[SIM] wallpaper {file} decode failed ({e})");
            None
        }
    }
}

/// Writes a user theme like the device does (replace same name, else next free `USRn`).
fn save_user_theme(pack: &ThemePack, themes: &[ThemeEntryInfo]) -> Result<(), String> {
    if themes
        .iter()
        .any(|t| t.source != "Mine" && t.pack.name.eq_ignore_ascii_case(&pack.name))
    {
        return Err(format!("\"{}\" is already a theme name", pack.name));
    }
    let dir = PathBuf::from(USER_DIR);
    fs::create_dir_all(&dir).map_err(|e| format!("Save failed: {e}"))?;
    let existing = read_dir_packs(&dir);
    let file = match existing
        .iter()
        .find(|(f, p)| is_user_file(f) && p.name.eq_ignore_ascii_case(&pack.name))
    {
        Some((f, _)) => f.clone(),
        None => {
            if existing.iter().filter(|(f, _)| is_user_file(f)).count() >= MAX_USER_THEMES {
                return Err(format!("Theme limit reached ({MAX_USER_THEMES})"));
            }
            (1..=99)
                .map(|n| format!("USR{n}.THE"))
                .find(|f| !dir.join(f).exists())
                .ok_or_else(|| String::from("No free theme slot"))?
        }
    };
    let tmp = dir.join("SAVE.TMP");
    fs::write(&tmp, theme_pack::encode(pack)).map_err(|e| format!("Save failed: {e}"))?;
    fs::rename(&tmp, dir.join(&file)).map_err(|e| format!("Save failed: {e}"))
}

pub struct SimThemes {
    ctl: ThemeController,
    save_req: Rc<RefCell<Option<String>>>,
    thumbs_wanted: Rc<std::cell::Cell<bool>>,
}

impl SimThemes {
    pub fn new(ui: &MetisMeshWindow) -> Self {
        let ts = ui.global::<ThemeSettings>();
        let save_req: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let thumbs_wanted = Rc::new(std::cell::Cell::new(false));
        {
            let req = save_req.clone();
            ts.on_save_theme(move |name| *req.borrow_mut() = Some(name.to_string()));
        }
        {
            let wanted = thumbs_wanted.clone();
            ts.on_thumbs_needed(move || wanted.set(true));
        }
        {
            let ui_weak = ui.as_weak();
            ts.on_open_market(move |kind| {
                if let Some(ui) = ui_weak.upgrade() {
                    theme_catalog::open_market(&ui, kind.as_str());
                    // The simulator has no Market runtime to answer the category request.
                    let cat = if kind.as_str() == "wallpapers" { "Wallpapers" } else { "Themes" };
                    ui.set_market_category(SharedString::from(cat));
                }
            });
        }
        theme_catalog::wire_customize(ui);
        let mut ctl = ThemeController::new();
        ctl.set_themes(list_themes());
        ctl.set_wallpapers(list_wallpapers());
        Self { ctl, save_req, thumbs_wanted }
    }

    /// Same per-frame contract as the firmware's `ThemeUi::poll`.
    pub fn poll(&mut self, ui: &MetisMeshWindow) -> ThemeSync {
        let save = self.save_req.borrow_mut().take();
        if let Some(raw) = save {
            self.save(ui, &raw);
        }
        if self.thumbs_wanted.get() {
            if let Some(file) = self.ctl.next_missing_thumb() {
                let thumb = decode_wallpaper(&file)
                    .and_then(|px| theme_catalog::thumb_from_rgb565(&px, WALLPAPER_W, WALLPAPER_H));
                self.ctl.set_thumb(&file, thumb);
            }
        }
        self.ctl.sync(ui)
    }

    fn save(&mut self, ui: &MetisMeshWindow, raw: &str) {
        let ts = ui.global::<ThemeSettings>();
        let author = ui.get_node_name();
        let themes = list_themes();
        let result = self
            .ctl
            .build_user_theme(ui, raw, author.as_str())
            .and_then(|pack| save_user_theme(&pack, &themes).map(|_| pack.name));
        match result {
            Ok(name) => {
                self.ctl.set_themes(list_themes());
                self.ctl.select_saved(ui, &name);
                ts.set_save_status(SharedString::from(format!("Saved \"{name}\"")));
            }
            Err(e) => {
                eprintln!("[SIM] save theme failed: {e}");
                ts.set_save_status(SharedString::from(e));
            }
        }
    }
}
