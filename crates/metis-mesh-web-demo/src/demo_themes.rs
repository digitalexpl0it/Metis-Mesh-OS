//! Browser demo host for the Display & Theme pickers.
//!
//! Uses the same [`ThemeController`] as the firmware and simulator. There is no filesystem in
//! the browser, so the built-in themes (the exact `.THE` files the device seeds), the repo's
//! Market themes and the Market wallpapers are embedded, and "Save as theme" keeps user themes
//! in memory for the session.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use metis_mesh_core::theme_pack::{self, ThemePack};
use metis_mesh_core::wallpaper::{self, WALLPAPER_H, WALLPAPER_W};
use metis_mesh_ui::theme_catalog::{self, ThemeController, ThemeEntryInfo, WallpaperInfo};
use metis_mesh_ui::{MetisMeshWindow, Theme, ThemeSettings};
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, SharedString};

macro_rules! packs {
    ($dir:literal; $($file:literal),* $(,)?) => {
        &[$(($file, include_bytes!(concat!($dir, $file)) as &[u8])),*]
    };
}

/// Same files and order as the firmware's `BUILTIN_PACKS`.
const BUILTIN_THEMES: &[(&str, &[u8])] = packs!(
    "../../metis-mesh-firmware/assets/packs/THEMES/";
    "CYAN.THE", "AMBER.THE", "DAYLIGHT.THE", "HICON.THE", "SOLAR.THE", "NORDIC.THE", "EMERALD.THE",
);

/// Stand-ins for packs installed from the Market.
const MARKET_THEMES: &[(&str, &[u8])] = packs!(
    "../../../market/packs/THEMES/";
    "GALCYN.THE", "GALPNK.THE", "GALVLT.THE", "NEONJP.THE", "OPS.THE", "RADIO.THE", "SAKURA.THE",
    "TERM.THE",
);

const WALLPAPERS: &[(&str, &[u8])] = packs!(
    "../../../market/packs/WPAPER/";
    "ALPINE.PNG", "MESHCOL.PNG", "ORBIT.PNG", "SIERRA.PNG", "TOPO.PNG", "PCBSCHEM.PNG",
    "PCBDARK.PNG", "EWAVE.PNG", "EWAVECOL.PNG", "RADIOWAV.PNG", "RWAVECOL.PNG", "SOLARSYS.PNG",
    "SNDWAVE.PNG",
);

const MAX_USER_THEMES: usize = 24;

fn decode_packs(list: &[(&str, &[u8])], source: &'static str, out: &mut Vec<ThemeEntryInfo>) {
    let mut found: Vec<ThemePack> = Vec::new();
    for (file, raw) in list {
        match theme_pack::decode(raw) {
            Ok(pack) if !pack.name.trim().is_empty() => found.push(pack),
            Ok(_) => log(&format!("theme {file} has no name (skipped)")),
            Err(e) => log(&format!("theme {file} invalid ({e:?})")),
        }
    }
    if source != "Built-in" {
        found.sort_by_key(|p| p.name.to_ascii_lowercase());
    }
    for pack in found {
        if !out.iter().any(|t| t.pack.name.eq_ignore_ascii_case(&pack.name)) {
            out.push(ThemeEntryInfo { pack, source });
        }
    }
}

fn log(msg: &str) {
    #[cfg(target_arch = "wasm32")]
    web_sys::console::warn_1(&format!("[demo] {msg}").into());
    #[cfg(not(target_arch = "wasm32"))]
    eprintln!("[demo] {msg}");
}

fn decode_wallpaper(file: &str) -> Option<Vec<u16>> {
    let (_, raw) = WALLPAPERS.iter().find(|(f, _)| f.eq_ignore_ascii_case(file))?;
    match wallpaper::decode_wallpaper_rgb565(raw) {
        Ok(img) => Some(img.rgb565),
        Err(e) => {
            log(&format!("wallpaper {file} decode failed ({e})"));
            None
        }
    }
}

fn rgb565_to_image(px: &[u16]) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(WALLPAPER_W, WALLPAPER_H);
    for (dst, src) in buf.make_mut_slice().iter_mut().zip(px.iter()) {
        let r = (((src >> 11) & 0x1F) as u8) << 3;
        let g = (((src >> 5) & 0x3F) as u8) << 2;
        let b = ((src & 0x1F) as u8) << 3;
        *dst = Rgba8Pixel { r, g, b, a: 255 };
    }
    Image::from_rgba8(buf)
}

pub struct DemoThemes {
    ctl: ThemeController,
    user: Vec<ThemePack>,
    save_req: Rc<RefCell<Option<String>>>,
    thumbs_wanted: Rc<Cell<bool>>,
    /// Wallpaper file currently pushed to `wallpaper-image` (avoids re-decoding each frame).
    shown_wallpaper: Option<String>,
}

impl DemoThemes {
    pub fn new(ui: &MetisMeshWindow) -> Self {
        let ts = ui.global::<ThemeSettings>();
        let save_req: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let thumbs_wanted = Rc::new(Cell::new(false));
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
                    // The demo Market lists theme packs under Themes and has no wallpaper list.
                    ui.set_market_category(SharedString::from("Themes"));
                }
            });
        }
        theme_catalog::wire_customize(ui);

        let mut me = Self {
            ctl: ThemeController::new(),
            user: Vec::new(),
            save_req,
            thumbs_wanted,
            shown_wallpaper: None,
        };
        me.ctl.set_themes(me.themes());
        me.ctl.set_wallpapers(
            WALLPAPERS
                .iter()
                .map(|(file, _)| WallpaperInfo {
                    file: String::from(*file),
                    label: wallpaper::pretty_label(file),
                })
                .collect(),
        );
        me
    }

    fn themes(&self) -> Vec<ThemeEntryInfo> {
        let mut out = Vec::new();
        decode_packs(BUILTIN_THEMES, "Built-in", &mut out);
        decode_packs(MARKET_THEMES, "Market", &mut out);
        for pack in &self.user {
            if !out.iter().any(|t| t.pack.name.eq_ignore_ascii_case(&pack.name)) {
                out.push(ThemeEntryInfo { pack: pack.clone(), source: "Mine" });
            }
        }
        out
    }

    /// Same per-frame contract as the firmware's `ThemeUi::poll`.
    pub fn poll(&mut self, ui: &MetisMeshWindow) {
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
        let sync = self.ctl.sync(ui);
        if sync.wallpaper_changed || sync.theme_changed {
            self.refresh_wallpaper_image(ui);
        }
    }

    fn refresh_wallpaper_image(&mut self, ui: &MetisMeshWindow) {
        let theme = ui.global::<Theme>();
        let file = theme.get_bg_image_name().to_string();
        if theme.get_bg_mode().as_str() != "Image" || file.is_empty() {
            ui.set_wallpaper_image_ready(false);
            self.shown_wallpaper = None;
            return;
        }
        if self.shown_wallpaper.as_deref() == Some(file.as_str()) {
            ui.set_wallpaper_image_ready(true);
            return;
        }
        match decode_wallpaper(&file) {
            Some(px) => {
                ui.set_wallpaper_image(rgb565_to_image(&px));
                ui.set_wallpaper_image_ready(true);
                self.shown_wallpaper = Some(file);
            }
            None => {
                ui.set_wallpaper_image_ready(false);
                self.shown_wallpaper = None;
            }
        }
    }

    fn save(&mut self, ui: &MetisMeshWindow, raw: &str) {
        let ts = ui.global::<ThemeSettings>();
        let author = ui.get_node_name();
        let result = self
            .ctl
            .build_user_theme(ui, raw, author.as_str())
            .and_then(|pack| self.store_user_theme(pack));
        match result {
            Ok(name) => {
                self.ctl.set_themes(self.themes());
                self.ctl.select_saved(ui, &name);
                ts.set_save_status(SharedString::from(format!("Saved \"{name}\" (this session)")));
            }
            Err(e) => {
                log(&format!("save theme failed: {e}"));
                ts.set_save_status(SharedString::from(e));
            }
        }
    }

    /// Replaces a user theme with the same name, else appends (mirrors the device rules).
    fn store_user_theme(&mut self, pack: ThemePack) -> Result<String, String> {
        let mut builtin = Vec::new();
        decode_packs(BUILTIN_THEMES, "Built-in", &mut builtin);
        decode_packs(MARKET_THEMES, "Market", &mut builtin);
        if builtin.iter().any(|t| t.pack.name.eq_ignore_ascii_case(&pack.name)) {
            return Err(format!("\"{}\" is already a theme name", pack.name));
        }
        let name = pack.name.clone();
        if let Some(slot) = self.user.iter_mut().find(|p| p.name.eq_ignore_ascii_case(&name)) {
            *slot = pack;
        } else if self.user.len() >= MAX_USER_THEMES {
            return Err(format!("Theme limit reached ({MAX_USER_THEMES})"));
        } else {
            self.user.push(pack);
        }
        Ok(name)
    }
}
