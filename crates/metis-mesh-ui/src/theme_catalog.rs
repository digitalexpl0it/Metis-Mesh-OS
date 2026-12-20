//! Display & Theme picker state shared by the firmware and the simulator.
//!
//! The UI owns the user's theme *preferences* (`ThemeSettings` global); the host owns the
//! list of installed themes and wallpapers. [`ThemeController::sync`] runs every frame: it
//! compares the preferences against the last applied set without allocating, and only when
//! something changed resolves the palette (`metis_mesh_core::theme::resolve`), pushes it to
//! the `Theme` global and rebuilds the filmstrip models.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use metis_mesh_core::theme::{self, Customize, ResolvedTheme, ThemePrefs, DEFAULT_THEME};
use metis_mesh_core::theme_pack::ThemePack;
use slint::{Color, ComponentHandle, Image, ModelRc, SharedString, VecModel};

pub use crate::theme_preview::{thumb_from_rgb565, Pixels};
use crate::theme_preview::{brighter, theme_preview, wallpaper_preview};
use crate::{MetisMeshWindow, PickerCardData, SwatchData, Theme, ThemeSettings};

/// Most wallpaper thumbnails decoded per catalog (each 80×60 RGBA ≈ 19 KB of PSRAM).
pub const MAX_THUMBS: usize = 24;

/// One installed theme as listed by the host.
#[derive(Clone, Debug)]
pub struct ThemeEntryInfo {
    pub pack: ThemePack,
    /// Card tag: "Built-in", "Market" or "Mine".
    pub source: &'static str,
}

/// One installed wallpaper image as listed by the host.
#[derive(Clone, Debug)]
pub struct WallpaperInfo {
    /// Canonical 8.3 filename stored in `bg_image_name`.
    pub file: String,
    pub label: String,
}

struct Wallpaper {
    info: WallpaperInfo,
    thumb: Option<Pixels>,
    /// Decode attempted (success or not) — never retried until the list reloads.
    tried: bool,
}

/// What changed during [`ThemeController::sync`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThemeSync {
    /// The resolved palette changed.
    pub theme_changed: bool,
    /// The concrete background mode or wallpaper file changed: reload the wallpaper image.
    pub wallpaper_changed: bool,
}

/// Inputs that change what unselected theme cards look like.
#[derive(Clone, PartialEq, Eq)]
struct PreviewKey {
    bg_mode: String,
    bg_image_name: String,
    high_contrast: bool,
    has_thumb: bool,
}

#[derive(Default)]
pub struct ThemeController {
    themes: Vec<ThemeEntryInfo>,
    wallpapers: Vec<Wallpaper>,
    applied_prefs: Option<ThemePrefs>,
    resolved: Option<ResolvedTheme>,
    models_dirty: bool,
    /// Re-center both strips on the selection at the next rebuild (catalog changed).
    snap_pending: bool,
    /// Unselected theme-card previews, valid for `preview_key`.
    previews: Vec<Option<Image>>,
    preview_key: Option<PreviewKey>,
}

impl ThemeController {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the installed-theme catalog (boot, Market install, storage hot-plug, save).
    pub fn set_themes(&mut self, themes: Vec<ThemeEntryInfo>) {
        self.themes = themes;
        self.previews.clear();
        self.invalidate();
    }

    /// Replaces the wallpaper catalog, keeping thumbnails already decoded for the same files.
    pub fn set_wallpapers(&mut self, list: Vec<WallpaperInfo>) {
        let old = core::mem::take(&mut self.wallpapers);
        self.wallpapers = list
            .into_iter()
            .map(|info| {
                let thumb = old
                    .iter()
                    .find(|w| w.info.file == info.file)
                    .and_then(|w| w.thumb.clone());
                Wallpaper { tried: thumb.is_some(), thumb, info }
            })
            .collect();
        self.preview_key = None;
        self.invalidate();
    }

    /// Next wallpaper that still needs a thumbnail (`None` when done or at the cap).
    pub fn next_missing_thumb(&self) -> Option<String> {
        let tried = self.wallpapers.iter().filter(|w| w.tried).count();
        if tried >= MAX_THUMBS {
            return None;
        }
        self.wallpapers.iter().find(|w| !w.tried).map(|w| w.info.file.clone())
    }

    /// Records a decode attempt (`None` = the file could not be decoded).
    pub fn set_thumb(&mut self, file: &str, thumb: Option<Pixels>) {
        if let Some(w) = self.wallpapers.iter_mut().find(|w| w.info.file == file) {
            w.tried = true;
            if thumb.is_some() {
                w.thumb = thumb;
                // Theme-card previews only use the selected wallpaper's thumb, and
                // `PreviewKey::has_thumb` already notices when that one arrives. Clearing
                // them here redrew every card once per thumbnail (seconds on the device).
                self.models_dirty = true;
            }
        }
    }

    pub fn find_pack(&self, name: &str) -> Option<&ThemePack> {
        self.themes.iter().find(|t| t.pack.name == name).map(|t| &t.pack)
    }

    /// Currently applied palette (None before the first sync).
    pub fn resolved(&self) -> Option<&ResolvedTheme> {
        self.resolved.as_ref()
    }

    /// Forces a re-resolve + model rebuild on the next [`sync`](Self::sync).
    pub fn invalidate(&mut self) {
        self.applied_prefs = None;
        self.models_dirty = true;
        self.snap_pending = true;
    }

    /// Builds the pack for "Save as theme": the current look (theme + overrides) without the
    /// high-contrast accessibility override, which stays a separate switch.
    #[inline(never)]
    pub fn build_user_theme(&self, ui: &MetisMeshWindow, raw_name: &str, author: &str) -> Result<ThemePack, String> {
        let name = theme::sanitize_theme_name(raw_name).ok_or_else(|| String::from("Enter a theme name"))?;
        let mut prefs = read_theme_prefs(ui);
        prefs.high_contrast = false;
        let r = theme::resolve(self.find_pack(&prefs.theme_pack), &prefs);
        Ok(ThemePack::from_resolved(&name, author, &r))
    }

    /// Selects a just-saved theme: its pack already contains the overrides, so they are cleared.
    #[inline(never)]
    pub fn select_saved(&mut self, ui: &MetisMeshWindow, name: &str) {
        let mut prefs = read_theme_prefs(ui);
        prefs.theme_pack = String::from(name);
        prefs.reset_overrides();
        write_theme_prefs(ui, &prefs);
        self.invalidate();
    }

    /// Per-frame poll. Cheap when nothing changed (no heap allocation).
    #[inline(never)]
    pub fn sync(&mut self, ui: &MetisMeshWindow) -> ThemeSync {
        let unchanged = self
            .applied_prefs
            .as_ref()
            .is_some_and(|p| prefs_match(ui, p));
        if unchanged && !self.models_dirty {
            return ThemeSync::default();
        }

        let mut prefs = read_theme_prefs(ui);
        // A theme that is no longer installed (deleted Market pack, corrupt file) falls back
        // to the default theme once the catalog is known.
        if !self.themes.is_empty() && self.find_pack(&prefs.theme_pack).is_none() {
            prefs.theme_pack = String::from(DEFAULT_THEME);
            prefs.reset_overrides();
            write_theme_prefs(ui, &prefs);
        }

        let snap = self.snap_pending
            || self
                .applied_prefs
                .as_ref()
                .map_or(true, |p| p.theme_pack != prefs.theme_pack || p.bg_mode != prefs.bg_mode);

        let resolved = theme::resolve(self.find_pack(&prefs.theme_pack), &prefs);
        let mut out = ThemeSync::default();
        if self.resolved.as_ref() != Some(&resolved) {
            out.wallpaper_changed = self.resolved.as_ref().map_or(true, |old| {
                old.bg_mode != resolved.bg_mode || old.bg_image_name != resolved.bg_image_name
            });
            out.theme_changed = true;
            apply_resolved_theme(ui, &resolved);
            self.resolved = Some(resolved);
        }

        if out.theme_changed || self.models_dirty || self.applied_prefs.as_ref() != Some(&prefs) {
            self.rebuild_models(ui, &prefs, snap);
            self.models_dirty = false;
            self.snap_pending = false;
        }
        self.applied_prefs = Some(prefs);
        out
    }

    fn thumb(&self, file: &str) -> Option<&Pixels> {
        self.wallpapers
            .iter()
            .find(|w| w.info.file == file)
            .and_then(|w| w.thumb.as_ref())
    }

    #[inline(never)]
    fn rebuild_models(&mut self, ui: &MetisMeshWindow, prefs: &ThemePrefs, snap: bool) {
        let ts = ui.global::<ThemeSettings>();
        let image_thumb = if prefs.bg_mode == theme::bg::IMAGE {
            self.thumb(&prefs.bg_image_name).cloned()
        } else {
            None
        };

        // Unselected cards preview "what you get if you tap it": the theme as designed, with
        // the user's wallpaper choice and accessibility override kept. They only change when
        // those inputs change, so they are cached; the selected card is redrawn every time.
        let key = PreviewKey {
            bg_mode: prefs.bg_mode.clone(),
            bg_image_name: prefs.bg_image_name.clone(),
            high_contrast: prefs.high_contrast,
            has_thumb: image_thumb.is_some(),
        };
        if self.preview_key.as_ref() != Some(&key) || self.previews.len() != self.themes.len() {
            self.previews = alloc::vec![None; self.themes.len()];
            self.preview_key = Some(key);
        }
        let mut preview_prefs = prefs.clone();
        preview_prefs.reset_overrides();

        let mut selected_idx = 0usize;
        let mut cards: Vec<PickerCardData> = Vec::with_capacity(self.themes.len());
        for (i, t) in self.themes.iter().enumerate() {
            let selected = t.pack.name == prefs.theme_pack;
            let preview = if selected {
                selected_idx = i;
                let r = theme::resolve(Some(&t.pack), prefs);
                theme_preview(&r, image_thumb.as_ref())
            } else if let Some(img) = self.previews[i].clone() {
                img
            } else {
                let r = theme::resolve(Some(&t.pack), &preview_prefs);
                let img = theme_preview(&r, image_thumb.as_ref());
                self.previews[i] = Some(img.clone());
                img
            };
            let label = if selected && prefs.edited() {
                alloc::format!("{} *", t.pack.name)
            } else {
                t.pack.name.clone()
            };
            cards.push(PickerCardData {
                key: SharedString::from(t.pack.name.as_str()),
                label: SharedString::from(label.as_str()),
                tag: SharedString::from(t.source),
                preview,
                selected,
            });
        }
        ts.set_cards(ModelRc::new(VecModel::from(cards)));

        // Wallpaper strip: theme background, black, then each installed image.
        let theme_bg = theme::resolve_pack(self.find_pack(&prefs.theme_pack));
        let theme_bg_thumb = if theme_bg.bg_mode == theme::bg::IMAGE {
            self.thumb(&theme_bg.bg_image_name)
        } else {
            None
        };
        let mut walls: Vec<PickerCardData> = Vec::with_capacity(self.wallpapers.len() + 2);
        let mut wall_idx = 0usize;
        walls.push(PickerCardData {
            key: SharedString::from("@theme"),
            label: SharedString::from("Theme"),
            tag: SharedString::new(),
            preview: wallpaper_preview(Some(&theme_bg), theme_bg_thumb),
            selected: prefs.bg_mode == theme::bg::THEME,
        });
        let black = prefs.bg_mode == theme::bg::BLACK;
        if black {
            wall_idx = 1;
        }
        walls.push(PickerCardData {
            key: SharedString::from("@black"),
            label: SharedString::from("Black"),
            tag: SharedString::new(),
            preview: wallpaper_preview(None, None),
            selected: black,
        });
        let is_image = prefs.bg_mode == theme::bg::IMAGE;
        let mut wall_label = SharedString::from(prefs.bg_image_name.as_str());
        for w in &self.wallpapers {
            let selected = is_image && w.info.file == prefs.bg_image_name;
            if selected {
                wall_idx = walls.len();
                wall_label = SharedString::from(w.info.label.as_str());
            }
            walls.push(PickerCardData {
                key: SharedString::from(w.info.file.as_str()),
                label: SharedString::from(w.info.label.as_str()),
                tag: SharedString::new(),
                preview: wallpaper_preview(Some(&theme_bg), w.thumb.as_ref()),
                selected,
            });
        }
        ts.set_wallpapers(ModelRc::new(VecModel::from(walls)));
        ts.set_wallpaper_label(wall_label);

        self.publish_swatches(ui, prefs);

        if snap {
            ts.set_theme_index(selected_idx as i32);
            ts.set_wallpaper_index(wall_idx as i32);
        }
    }

    #[inline(never)]
    fn publish_swatches(&self, ui: &MetisMeshWindow, prefs: &ThemePrefs) {
        let ts = ui.global::<ThemeSettings>();
        let light = self.resolved.as_ref().is_some_and(|r| r.light_mode);
        let gradient = self.resolved.as_ref().map_or(true, |r| r.card_gradient);
        let sw = |a: u32, b: u32, selected: bool| SwatchData { a: argb(a), b: argb(b), selected };
        let model = |v: Vec<SwatchData>| ModelRc::new(VecModel::from(v));

        let accent_on = prefs.override_mask & theme::ov::ACCENT != 0;
        ts.set_accent_swatches(model(
            theme::ACCENT_NAMES
                .iter()
                .filter_map(|n| {
                    let (a, _) = theme::accent_swatch(n, light)?;
                    Some(sw(a, a, accent_on && prefs.accent_name == *n))
                })
                .collect(),
        ));
        let tint_on = prefs.override_mask & theme::ov::CARD_TINT != 0;
        ts.set_tint_swatches(model(
            theme::CARD_TINTS
                .iter()
                .map(|c| {
                    let top = if gradient { brighter(*c) } else { *c };
                    sw(top, *c, tint_on && prefs.card_tint == *c)
                })
                .collect(),
        ));
        let grad_on = prefs.bg_mode == theme::bg::GRADIENT;
        ts.set_gradient_swatches(model(
            theme::BG_GRADIENTS
                .iter()
                .map(|(s, e)| sw(*s, *e, grad_on && prefs.bg_grad_start == *s && prefs.bg_grad_end == *e))
                .collect(),
        ));
        let solid_on = prefs.bg_mode == theme::bg::COLOR;
        ts.set_solid_swatches(model(
            theme::BG_SOLIDS
                .iter()
                .map(|c| sw(*c, *c, solid_on && prefs.bg_solid == *c))
                .collect(),
        ));
    }
}

fn argb(v: u32) -> Color {
    Color::from_argb_encoded(v)
}

/// Handles the Customize panel (`ThemeSettings.customize(kind, index)`) for any host.
#[inline(never)]
pub fn wire_customize(ui: &MetisMeshWindow) {
    let ui_weak = ui.as_weak();
    ui.global::<ThemeSettings>().on_customize(move |kind, index| {
        let Some(ui) = ui_weak.upgrade() else { return };
        let i = usize::try_from(index).unwrap_or(usize::MAX);
        let action = match kind.as_str() {
            "accent" => Customize::Accent(i),
            "tint" => Customize::CardTint(i),
            "gradient" => Customize::ToggleCardGradient {
                currently_on: ui.global::<Theme>().get_card_gradient(),
            },
            "bg-gradient" => Customize::BgGradient(i),
            "bg-solid" => Customize::BgSolid(i),
            "reset" => Customize::Reset,
            _ => return,
        };
        let mut prefs = read_theme_prefs(&ui);
        prefs.customize(action);
        write_theme_prefs(&ui, &prefs);
    });
}

/// "Get more" card: opens the Market on the Themes or Wallpapers tile (Back returns to the hub).
#[inline(never)]
pub fn open_market(ui: &MetisMeshWindow, kind: &str) {
    let category = if kind == "wallpapers" { "Wallpapers" } else { "Themes" };
    ui.set_market_return_home(false);
    ui.set_active_app(SharedString::from("market"));
    ui.invoke_market_category_changed(SharedString::from(category));
}

/// Pushes a resolved palette into the `Theme` global.
#[inline(never)]
pub fn apply_resolved_theme(ui: &MetisMeshWindow, r: &ResolvedTheme) {
    let t = ui.global::<Theme>();
    t.set_light_mode(r.light_mode);
    t.set_high_contrast(r.high_contrast);
    t.set_card_gradient(r.card_gradient);
    t.set_bg_deep(argb(r.bg_deep));
    t.set_bg_mid(argb(r.bg_mid));
    t.set_bg_top_bar(argb(r.bg_top_bar));
    t.set_rail_glass(argb(r.rail_glass));
    t.set_card_tint_color(argb(r.card_tint));
    t.set_card_bg_hover(argb(r.card_bg_hover));
    t.set_card_border(argb(r.card_border));
    t.set_dock_bg(argb(r.dock_bg));
    t.set_drawer_bg(argb(r.drawer_bg));
    t.set_text_primary(argb(r.text_primary));
    t.set_text_secondary(argb(r.text_secondary));
    t.set_text_muted(argb(r.text_muted));
    t.set_accent(argb(r.accent));
    t.set_accent_soft(argb(r.accent_soft));
    t.set_bg_mode(SharedString::from(r.bg_mode.as_str()));
    t.set_bg_solid_color(argb(r.bg_solid));
    t.set_bg_grad_start(argb(r.bg_grad_start));
    t.set_bg_grad_end(argb(r.bg_grad_end));
    t.set_bg_image_name(SharedString::from(r.bg_image_name.as_str()));
}

/// Reads the user's theme preferences from the `ThemeSettings` global.
#[inline(never)]
pub fn read_theme_prefs(ui: &MetisMeshWindow) -> ThemePrefs {
    let ts = ui.global::<ThemeSettings>();
    ThemePrefs {
        theme_pack: ts.get_theme_pack().to_string(),
        override_mask: (ts.get_override_mask().clamp(0, 255) as u8) & theme::ov::ALL,
        accent_name: ts.get_accent_name().to_string(),
        card_tint: ts.get_card_tint().as_argb_encoded(),
        card_gradient: ts.get_card_gradient(),
        bg_mode: ts.get_bg_mode().to_string(),
        bg_solid: ts.get_bg_solid().as_argb_encoded(),
        bg_grad_start: ts.get_bg_grad_start().as_argb_encoded(),
        bg_grad_end: ts.get_bg_grad_end().as_argb_encoded(),
        bg_image_name: metis_mesh_core::wallpaper::migrate_legacy_name(ts.get_bg_image_name().as_str()),
        high_contrast: ts.get_high_contrast(),
    }
}

/// Writes theme preferences into the `ThemeSettings` global (boot / restore / customize).
#[inline(never)]
pub fn write_theme_prefs(ui: &MetisMeshWindow, p: &ThemePrefs) {
    let ts = ui.global::<ThemeSettings>();
    ts.set_theme_pack(SharedString::from(p.theme_pack.as_str()));
    ts.set_override_mask(i32::from(p.override_mask & theme::ov::ALL));
    ts.set_accent_name(SharedString::from(p.accent_name.as_str()));
    ts.set_card_tint(argb(p.card_tint));
    ts.set_card_gradient(p.card_gradient);
    ts.set_bg_mode(SharedString::from(p.bg_mode.as_str()));
    ts.set_bg_solid(argb(p.bg_solid));
    ts.set_bg_grad_start(argb(p.bg_grad_start));
    ts.set_bg_grad_end(argb(p.bg_grad_end));
    ts.set_bg_image_name(SharedString::from(p.bg_image_name.as_str()));
    ts.set_high_contrast(p.high_contrast);
}

/// Allocation-free comparison of the UI preferences against `p`.
#[inline(never)]
fn prefs_match(ui: &MetisMeshWindow, p: &ThemePrefs) -> bool {
    let ts = ui.global::<ThemeSettings>();
    ts.get_theme_pack().as_str() == p.theme_pack
        && ts.get_override_mask() == i32::from(p.override_mask)
        && ts.get_accent_name().as_str() == p.accent_name
        && ts.get_card_tint().as_argb_encoded() == p.card_tint
        && ts.get_card_gradient() == p.card_gradient
        && ts.get_bg_mode().as_str() == p.bg_mode
        && ts.get_bg_solid().as_argb_encoded() == p.bg_solid
        && ts.get_bg_grad_start().as_argb_encoded() == p.bg_grad_start
        && ts.get_bg_grad_end().as_argb_encoded() == p.bg_grad_end
        && ts.get_bg_image_name().as_str() == p.bg_image_name
        && ts.get_high_contrast() == p.high_contrast
}
