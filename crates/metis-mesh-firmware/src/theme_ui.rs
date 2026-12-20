//! Firmware host for the Display & Theme pickers.
//!
//! Owns the [`ThemeController`] (shared with the simulator): loads the theme catalog from
//! `/flash/THEMES`, the wallpaper list from `/flash/WPAPER` + `/sd/wpaper`, loads wallpaper
//! thumbnails in short batches after boot (cached on flash after the first decode),
//! handles "Save as theme", "Get more" and Customize, and applies theme changes live.
//!
//! Other modules (SD hot-plug, Market installs) only flag a refresh via
//! [`request_theme_refresh`] / [`request_wallpaper_refresh`]; the main loop does the I/O.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicBool, Ordering};

use esp_println::println;
use metis_mesh_ui::theme_catalog::{self, ThemeController, ThemeEntryInfo, WallpaperInfo};
use metis_mesh_ui::{MetisMeshWindow, ThemeSettings};
use slint::{ComponentHandle, SharedString};

use crate::flash_fs::FlashFs;
use crate::packs;
use crate::sd::SdService;
use crate::wallpapers;

static THEMES_DIRTY: AtomicBool = AtomicBool::new(true);
static WALLPAPERS_DIRTY: AtomicBool = AtomicBool::new(true);

/// Re-read `/flash/THEMES` on the next loop iteration (pack installed, SD import, save).
pub fn request_theme_refresh() {
    THEMES_DIRTY.store(true, Ordering::Relaxed);
}

/// Re-list wallpapers on the next loop iteration (Market install, SD mount / removal).
pub fn request_wallpaper_refresh() {
    WALLPAPERS_DIRTY.store(true, Ordering::Relaxed);
}

pub struct ThemeUi {
    ctl: ThemeController,
    save_req: Rc<RefCell<Option<String>>>,
    thumbs_wanted: Rc<Cell<bool>>,
    /// `(filename, source size)` from the last listing; keys the thumbnail cache.
    wallpaper_sizes: Vec<(String, u32)>,
}

impl ThemeUi {
    /// Registers the picker callbacks. The catalog loads on the first [`poll`](Self::poll).
    pub fn new(ui: &MetisMeshWindow) -> Self {
        let save_req: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        // Preload from boot: thumbnails are cached on flash, so this costs a few short passes
        // and Display & Theme opens ready. A missing cache entry decodes once.
        let thumbs_wanted = Rc::new(Cell::new(true));
        let ts = ui.global::<ThemeSettings>();
        {
            let req = save_req.clone();
            ts.on_save_theme(move |name| {
                *req.borrow_mut() = Some(String::from(name.as_str()));
            });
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
                }
            });
        }
        theme_catalog::wire_customize(ui);
        Self {
            ctl: ThemeController::new(),
            save_req,
            thumbs_wanted,
            wallpaper_sizes: Vec::new(),
        }
    }

    /// Per-frame: pending refreshes, save requests, one lazy thumbnail, then live apply.
    /// Returns `true` when the applied palette changed (callers persist via the debouncer).
    pub fn poll(
        &mut self,
        ui: &MetisMeshWindow,
        fs: &mut FlashFs,
        mut sd: Option<&mut SdService<'_, '_>>,
    ) -> bool {
        if THEMES_DIRTY.swap(false, Ordering::Relaxed) {
            self.reload_themes(fs);
        }
        if WALLPAPERS_DIRTY.swap(false, Ordering::Relaxed) {
            self.reload_wallpapers(fs, sd.as_deref_mut());
        }
        let save = self.save_req.borrow_mut().take();
        if let Some(raw) = save {
            self.save(ui, fs, &raw);
        }
        if self.thumbs_wanted.get() {
            self.next_thumb(fs, sd.as_deref_mut());
        }
        let sync = self.ctl.sync(ui);
        if sync.wallpaper_changed {
            wallpapers::refresh_wallpaper_image(ui, fs, sd);
        }
        sync.theme_changed
    }

    #[inline(never)]
    fn reload_themes(&mut self, fs: &mut FlashFs) {
        let themes: Vec<ThemeEntryInfo> = packs::list_theme_entries(fs)
            .into_iter()
            .map(|e| ThemeEntryInfo {
                source: e.source.label(),
                pack: e.pack,
            })
            .collect();
        println!("theme_ui: {} themes installed", themes.len());
        self.ctl.set_themes(themes);
    }

    #[inline(never)]
    fn reload_wallpapers(&mut self, fs: &mut FlashFs, sd: Option<&mut SdService<'_, '_>>) {
        let entries = wallpapers::list_wallpapers(fs, sd);
        wallpapers::prune_thumbs(&entries, fs);
        self.wallpaper_sizes = entries.iter().map(|w| (w.filename.clone(), w.size)).collect();
        let list: Vec<WallpaperInfo> = entries
            .into_iter()
            .map(|w| WallpaperInfo {
                file: w.filename,
                label: w.label,
            })
            .collect();
        self.ctl.set_wallpapers(list);
    }

    /// Loads thumbnails until about 30 ms have passed, so cached ones arrive together (one
    /// model rebuild) while a full PNG decode still takes a pass of its own.
    #[inline(never)]
    fn next_thumb(&mut self, fs: &mut FlashFs, mut sd: Option<&mut SdService<'_, '_>>) {
        let started = embassy_time::Instant::now();
        while let Some(file) = self.ctl.next_missing_thumb() {
            let size = self
                .wallpaper_sizes
                .iter()
                .find(|(f, _)| *f == file)
                .map_or(0, |(_, s)| *s);
            let thumb = wallpapers::load_wallpaper_thumb(&file, size, fs, sd.as_deref_mut());
            self.ctl.set_thumb(&file, thumb);
            if started.elapsed() >= embassy_time::Duration::from_millis(30) {
                break;
            }
        }
    }

    #[inline(never)]
    fn save(&mut self, ui: &MetisMeshWindow, fs: &mut FlashFs, raw: &str) {
        let ts = ui.global::<ThemeSettings>();
        let author = ui.get_node_name();
        let result = self
            .ctl
            .build_user_theme(ui, raw, author.as_str())
            .and_then(|pack| packs::save_user_theme(fs, &pack).map(|file| (pack.name, file)));
        match result {
            Ok((name, file)) => {
                println!("theme_ui: saved theme '{name}' -> {file}");
                self.reload_themes(fs);
                self.ctl.select_saved(ui, &name);
                ts.set_save_status(SharedString::from(format!("Saved \"{name}\"").as_str()));
                crate::boot::publish_flash_usage(ui, fs);
                crate::show_toast(ui, "success", "Theme Saved", &name);
            }
            Err(e) => {
                println!("theme_ui: save theme failed ({e})");
                ts.set_save_status(SharedString::from(e.as_str()));
                crate::show_toast(ui, "error", "Theme Not Saved", &e);
            }
        }
    }
}
