//! Theme resolution: built-in defaults, then the selected theme pack, then user overrides
//! (accent, card tint, card gradient, background), then the optional high-contrast override.
//!
//! Every theme (including the built-in "Cyan Steel" default) is a [`ThemePack`]; the UI only
//! consumes the flat [`ResolvedTheme`] produced here, so the device, the simulator and the
//! theme-card previews always agree on the exact colors.

use alloc::string::String;

use crate::theme_pack::ThemePack;

/// Theme selected on a fresh device (and the fallback when a pack is missing or corrupt).
pub const DEFAULT_THEME: &str = "Cyan Steel";

/// Bits of [`ThemePrefs::override_mask`] (persisted in Settings — never renumber).
pub mod ov {
    pub const ACCENT: u8 = 1 << 0;
    pub const CARD_TINT: u8 = 1 << 1;
    pub const CARD_GRADIENT: u8 = 1 << 2;
    pub const ALL: u8 = ACCENT | CARD_TINT | CARD_GRADIENT;
}

/// Background preference values (`ThemePrefs::bg_mode`).
pub mod bg {
    /// Follow the selected theme's own background.
    pub const THEME: &str = "Theme";
    pub const BLACK: &str = "Black";
    pub const IMAGE: &str = "Image";
    /// Custom gradient (a user override).
    pub const GRADIENT: &str = "Gradient";
    /// Custom solid color (a user override).
    pub const COLOR: &str = "Color";
}

/// Accent swatch names offered by the Customize panel.
pub const ACCENT_NAMES: [&str; 7] = ["Cyan", "Emerald", "Amber", "Violet", "Coral", "Cobalt", "Teal"];

/// Card tint swatches (ARGB) offered by the Customize panel.
pub const CARD_TINTS: [u32; 7] = [
    0x8C00_0000, 0xCC16_1E2C, 0xCC0D_1D38, 0xCC0D_261F, 0xCC29_1C0E, 0xCC22_1233, 0xC8FF_FFFF,
];

/// Custom background gradients `(start, end)` offered by the Customize panel.
pub const BG_GRADIENTS: [(u32, u32); 7] = [
    (0xFF16_335E, 0xFF08_1224),
    (0xFF0F_3A2E, 0xFF07_1412),
    (0xFF3B_240C, 0xFF12_0B05),
    (0xFF2E_164A, 0xFF0D_081A),
    (0xFF3D_1226, 0xFF12_070D),
    (0xFF1E_293B, 0xFF09_0E18),
    (0xFFDB_EAFE, 0xFFCB_D5E1),
];

/// Custom solid background colors offered by the Customize panel.
pub const BG_SOLIDS: [u32; 7] = [
    0xFF0E_2140, 0xFF0D_2B26, 0xFF2B_1D0E, 0xFF24_1438, 0xFF2B_121E, 0xFF18_202C, 0xFFE8_EEF6,
];

/// One Customize-panel action (index into the matching swatch table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Customize {
    Accent(usize),
    CardTint(usize),
    /// Flip card gradients relative to what is currently shown.
    ToggleCardGradient { currently_on: bool },
    BgGradient(usize),
    BgSolid(usize),
    Reset,
}

impl ThemePrefs {
    /// Applies a Customize-panel action. Out-of-range swatch indexes are ignored.
    pub fn customize(&mut self, action: Customize) {
        match action {
            Customize::Accent(i) => {
                if let Some(name) = ACCENT_NAMES.get(i) {
                    self.accent_name = String::from(*name);
                    self.override_mask |= ov::ACCENT;
                }
            }
            Customize::CardTint(i) => {
                if let Some(c) = CARD_TINTS.get(i) {
                    self.card_tint = *c;
                    self.override_mask |= ov::CARD_TINT;
                }
            }
            Customize::ToggleCardGradient { currently_on } => {
                self.card_gradient = !currently_on;
                self.override_mask |= ov::CARD_GRADIENT;
            }
            Customize::BgGradient(i) => {
                if let Some((s, e)) = BG_GRADIENTS.get(i) {
                    self.bg_grad_start = *s;
                    self.bg_grad_end = *e;
                    self.bg_mode = String::from(bg::GRADIENT);
                }
            }
            Customize::BgSolid(i) => {
                if let Some(c) = BG_SOLIDS.get(i) {
                    self.bg_solid = *c;
                    self.bg_mode = String::from(bg::COLOR);
                }
            }
            Customize::Reset => self.reset_overrides(),
        }
    }
}

/// User-owned theme preferences (persisted via Settings).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemePrefs {
    /// Selected theme pack display name.
    pub theme_pack: String,
    /// [`ov`] bits: which of the fields below override the theme.
    pub override_mask: u8,
    pub accent_name: String,
    pub card_tint: u32,
    pub card_gradient: bool,
    /// One of the [`bg`] values.
    pub bg_mode: String,
    pub bg_solid: u32,
    pub bg_grad_start: u32,
    pub bg_grad_end: u32,
    pub bg_image_name: String,
    /// Accessibility override applied on top of any theme.
    pub high_contrast: bool,
}

impl Default for ThemePrefs {
    fn default() -> Self {
        Self {
            theme_pack: String::from(DEFAULT_THEME),
            override_mask: 0,
            accent_name: String::from("Cyan"),
            card_tint: 0xCC0D_1D38,
            card_gradient: true,
            bg_mode: String::from(bg::THEME),
            bg_solid: 0xFF0E_2140,
            bg_grad_start: 0xFF16_335E,
            bg_grad_end: 0xFF08_1224,
            bg_image_name: String::new(),
            high_contrast: false,
        }
    }
}

impl ThemePrefs {
    /// True when the user changed anything on top of the selected theme (the "edited" badge).
    pub fn edited(&self) -> bool {
        self.override_mask & ov::ALL != 0 || is_custom_bg(&self.bg_mode)
    }

    /// Clears every override so the selected theme shows exactly as designed. The wallpaper
    /// choice (`Image` / `Black`) is kept: it is picked independently in the wallpaper strip.
    pub fn reset_overrides(&mut self) {
        self.override_mask = 0;
        if is_custom_bg(&self.bg_mode) || self.bg_mode.is_empty() {
            self.bg_mode = String::from(bg::THEME);
        }
    }
}

fn is_custom_bg(mode: &str) -> bool {
    mode == bg::GRADIENT || mode == bg::COLOR
}

/// Fully resolved palette consumed by the Slint `Theme` global and theme-card previews.
/// Colors are `0xAARRGGBB`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedTheme {
    pub light_mode: bool,
    pub high_contrast: bool,
    pub card_gradient: bool,
    pub bg_deep: u32,
    pub bg_mid: u32,
    pub bg_top_bar: u32,
    pub rail_glass: u32,
    pub card_tint: u32,
    pub card_bg_hover: u32,
    pub card_border: u32,
    pub dock_bg: u32,
    pub drawer_bg: u32,
    pub text_primary: u32,
    pub text_secondary: u32,
    pub text_muted: u32,
    pub accent: u32,
    pub accent_soft: u32,
    /// Concrete desktop background: `Gradient`, `Color`, `Image` or `Black`.
    pub bg_mode: String,
    pub bg_solid: u32,
    pub bg_grad_start: u32,
    pub bg_grad_end: u32,
    pub bg_image_name: String,
}

/// Built-in palette used for any field a pack leaves unset.
fn base(light: bool) -> ResolvedTheme {
    if light {
        ResolvedTheme {
            light_mode: true,
            high_contrast: false,
            card_gradient: true,
            bg_deep: 0xFFE8_EEF6,
            bg_mid: 0xFFDC_E4EE,
            bg_top_bar: 0xDDF1_F5F9,
            rail_glass: 0xCCFF_FFFF,
            card_tint: 0xC8FF_FFFF,
            card_bg_hover: 0xE6FF_FFFF,
            card_border: 0x280F_172A,
            dock_bg: 0xE0F1_F5F9,
            drawer_bg: 0xF2F8_FAFC,
            text_primary: 0xFF0B_1220,
            text_secondary: 0xFF33_4155,
            text_muted: 0xFF47_5569,
            accent: 0xFF02_84C7,
            accent_soft: 0x331D_4ED8,
            bg_mode: String::from(bg::GRADIENT),
            bg_solid: 0xFFE8_EEF6,
            bg_grad_start: 0xFFDB_EAFE,
            bg_grad_end: 0xFFCB_D5E1,
            bg_image_name: String::new(),
        }
    } else {
        ResolvedTheme {
            light_mode: false,
            high_contrast: false,
            card_gradient: true,
            bg_deep: 0xFF06_080C,
            bg_mid: 0xCC1C_222E,
            bg_top_bar: 0xB800_0000,
            rail_glass: 0xA800_0000,
            card_tint: 0xCC0D_1D38,
            card_bg_hover: 0xB800_0000,
            card_border: 0x24FF_FFFF,
            dock_bg: 0xB800_0000,
            drawer_bg: 0xF005_070B,
            text_primary: 0xFFF1_F5F9,
            text_secondary: 0xFF94_A3B8,
            text_muted: 0xFF64_748B,
            accent: 0xFF38_BDF8,
            accent_soft: 0x331D_4ED8,
            bg_mode: String::from(bg::GRADIENT),
            bg_solid: 0xFF0E_2140,
            bg_grad_start: 0xFF16_335E,
            bg_grad_end: 0xFF08_1224,
            bg_image_name: String::new(),
        }
    }
}

/// `(accent, accent_soft)` for a named swatch; `None` for unknown names.
pub fn accent_swatch(name: &str, light: bool) -> Option<(u32, u32)> {
    Some(match name {
        "Cyan" => (if light { 0xFF02_84C7 } else { 0xFF38_BDF8 }, 0x331D_4ED8),
        "Emerald" => (0xFF22_C55E, 0x3316_A34A),
        "Amber" => (0xFFF5_9E0B, 0x33D9_7706),
        "Violet" => (0xFFA8_55F7, 0x3393_33EA),
        "Coral" => (0xFFF4_3F5E, 0x33E1_1D48),
        "Cobalt" => (0xFF3B_82F6, 0x3325_63EB),
        "Teal" => (0xFF14_B8A6, 0x330D_9488),
        _ => return None,
    })
}

/// Normalizes a pack's `bg_mode` string to a concrete desktop mode.
fn concrete_bg_mode(mode: &str) -> &'static str {
    match mode {
        "Color" => bg::COLOR,
        "Image" => bg::IMAGE,
        "Black" => bg::BLACK,
        _ => bg::GRADIENT,
    }
}

/// The selected theme exactly as designed (no user overrides, no accessibility override).
#[inline(never)]
pub fn resolve_pack(pack: Option<&ThemePack>) -> ResolvedTheme {
    let light = pack.and_then(|p| p.light_mode).unwrap_or(false);
    let mut r = base(light);
    let Some(p) = pack else { return r };
    let pick = |v: Option<u32>, d: u32| v.unwrap_or(d);
    r.bg_deep = pick(p.bg_deep, r.bg_deep);
    r.bg_mid = pick(p.bg_mid, r.bg_mid);
    r.bg_top_bar = pick(p.bg_top_bar, r.bg_top_bar);
    r.rail_glass = pick(p.rail_glass, r.rail_glass);
    r.card_tint = pick(p.card_tint, r.card_tint);
    r.card_bg_hover = pick(p.card_bg_hover, r.card_bg_hover);
    r.card_border = pick(p.card_border, r.card_border);
    r.dock_bg = pick(p.dock_bg, r.dock_bg);
    r.drawer_bg = pick(p.drawer_bg, r.drawer_bg);
    r.text_primary = pick(p.text_primary, r.text_primary);
    r.text_secondary = pick(p.text_secondary, r.text_secondary);
    r.text_muted = pick(p.text_muted, r.text_muted);
    r.accent = pick(p.accent, r.accent);
    r.accent_soft = pick(p.accent_soft, r.accent_soft);
    r.card_gradient = p.card_gradient.unwrap_or(r.card_gradient);
    r.bg_solid = pick(p.bg_solid, r.bg_solid);
    r.bg_grad_start = pick(p.bg_grad_start, r.bg_grad_start);
    r.bg_grad_end = pick(p.bg_grad_end, r.bg_grad_end);
    if let Some(mode) = p.bg_mode.as_deref() {
        r.bg_mode = String::from(concrete_bg_mode(mode));
    }
    if let Some(name) = p.bg_image_name.as_deref() {
        r.bg_image_name = crate::wallpaper::migrate_legacy_name(name);
    }
    // A pack asking for an image it does not name falls back to its gradient.
    if r.bg_mode == bg::IMAGE && r.bg_image_name.is_empty() {
        r.bg_mode = String::from(bg::GRADIENT);
    }
    r.high_contrast = p.high_contrast.unwrap_or(false);
    if r.high_contrast {
        apply_high_contrast(&mut r);
    }
    r
}

/// Full resolution: theme, then user overrides, then the high-contrast accessibility override.
#[inline(never)]
pub fn resolve(pack: Option<&ThemePack>, prefs: &ThemePrefs) -> ResolvedTheme {
    let mut r = resolve_pack(pack);
    let pack_hc = r.high_contrast;
    if prefs.override_mask & ov::ACCENT != 0 {
        if let Some((a, s)) = accent_swatch(&prefs.accent_name, r.light_mode) {
            r.accent = a;
            r.accent_soft = s;
        }
    }
    if !pack_hc {
        if prefs.override_mask & ov::CARD_TINT != 0 {
            r.card_tint = prefs.card_tint;
        }
        if prefs.override_mask & ov::CARD_GRADIENT != 0 {
            r.card_gradient = prefs.card_gradient;
        }
    }
    match prefs.bg_mode.as_str() {
        bg::BLACK => r.bg_mode = String::from(bg::BLACK),
        bg::IMAGE if !prefs.bg_image_name.is_empty() => {
            r.bg_mode = String::from(bg::IMAGE);
            r.bg_image_name = crate::wallpaper::migrate_legacy_name(&prefs.bg_image_name);
        }
        bg::GRADIENT => {
            r.bg_mode = String::from(bg::GRADIENT);
            r.bg_grad_start = prefs.bg_grad_start;
            r.bg_grad_end = prefs.bg_grad_end;
        }
        bg::COLOR => {
            r.bg_mode = String::from(bg::COLOR);
            r.bg_solid = prefs.bg_solid;
        }
        _ => {}
    }
    if prefs.high_contrast && !pack_hc {
        r.high_contrast = true;
        apply_high_contrast(&mut r);
    }
    r
}

/// Solid surfaces, strong borders and maximum-contrast text (keeps accent + background).
fn apply_high_contrast(r: &mut ResolvedTheme) {
    if r.light_mode {
        r.bg_deep = 0xFFFF_FFFF;
        r.bg_mid = 0xFFF1_F5F9;
        r.bg_top_bar = 0xFFFF_FFFF;
        r.rail_glass = 0xEBFF_FFFF;
        r.card_tint = 0xFFFF_FFFF;
        r.card_bg_hover = 0xFFE2_E8F0;
        r.card_border = 0xFF0F_172A;
        r.dock_bg = 0xF2FF_FFFF;
        r.drawer_bg = 0xF8FF_FFFF;
        r.text_primary = 0xFF00_0000;
        r.text_secondary = 0xFF1E_293B;
        r.text_muted = 0xFF33_4155;
    } else {
        r.bg_deep = 0xFF00_0000;
        r.bg_mid = 0xFF14_1414;
        r.bg_top_bar = 0xFF00_0000;
        r.rail_glass = 0xEB00_0000;
        r.card_tint = 0xFF00_0000;
        r.card_bg_hover = 0xFF16_1616;
        r.card_border = 0xFFFF_FFFF;
        r.dock_bg = 0xF200_0000;
        r.drawer_bg = 0xF800_0000;
        r.text_primary = 0xFFFF_FFFF;
        r.text_secondary = 0xFFE2_E8F0;
        r.text_muted = 0xFFCB_D5E1;
    }
    r.card_gradient = false;
}

/// Longest theme name accepted for "Save as theme" (fits a card label).
pub const MAX_THEME_NAME: usize = 20;

/// Cleans a user-typed theme name: printable ASCII only (the MCU font has no other glyphs),
/// collapsed inner whitespace, at most [`MAX_THEME_NAME`] chars. `None` when nothing is left.
pub fn sanitize_theme_name(raw: &str) -> Option<String> {
    let mut out = String::new();
    for word in raw.split_whitespace() {
        let word: String = word.chars().filter(|c| c.is_ascii_graphic()).collect();
        if word.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&word);
    }
    if out.len() > MAX_THEME_NAME {
        out.truncate(MAX_THEME_NAME);
        let trimmed = out.trim_end().len();
        out.truncate(trimmed);
    }
    (!out.is_empty()).then_some(out)
}

/// Legacy (pre-theme-pack) preset names → built-in theme pack names.
pub fn legacy_preset_to_pack(preset: &str) -> Option<&'static str> {
    Some(match preset {
        "Cyan Steel" => "Cyan Steel",
        "Emerald Tactical" => "Emerald Night",
        "Amber Night" => "Amber Night",
        "Daylight Crisp" => "Daylight Crisp",
        "High Contrast" => "High Contrast",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack(name: &str) -> ThemePack {
        ThemePack {
            name: String::from(name),
            ..ThemePack::default()
        }
    }

    #[test]
    fn missing_pack_resolves_to_cyan_steel_defaults() {
        let r = resolve(None, &ThemePrefs::default());
        assert!(!r.light_mode);
        assert_eq!(r.accent, 0xFF38_BDF8);
        assert_eq!(r.bg_mode, "Gradient");
        assert_eq!(r.bg_grad_start, 0xFF16_335E);
    }

    #[test]
    fn light_pack_falls_back_to_light_defaults() {
        let mut p = pack("Daylight Crisp");
        p.light_mode = Some(true);
        p.accent = Some(0xFF3B_82F6);
        let r = resolve(Some(&p), &ThemePrefs::default());
        assert!(r.light_mode);
        assert_eq!(r.text_primary, 0xFF0B_1220);
        assert_eq!(r.accent, 0xFF3B_82F6);
    }

    #[test]
    fn overrides_apply_only_when_masked() {
        let mut p = pack("Amber Night");
        p.accent = Some(0xFFF5_9E0B);
        p.card_tint = Some(0xCC29_1C0E);
        let mut prefs = ThemePrefs {
            accent_name: String::from("Violet"),
            card_tint: 0xCC11_2233,
            ..ThemePrefs::default()
        };
        let r = resolve(Some(&p), &prefs);
        assert_eq!(r.accent, 0xFFF5_9E0B);
        assert_eq!(r.card_tint, 0xCC29_1C0E);
        assert!(!prefs.edited());

        prefs.override_mask = ov::ACCENT | ov::CARD_TINT;
        let r = resolve(Some(&p), &prefs);
        assert_eq!(r.accent, 0xFFA8_55F7);
        assert_eq!(r.card_tint, 0xCC11_2233);
        assert!(prefs.edited());

        prefs.reset_overrides();
        assert!(!prefs.edited());
    }

    #[test]
    fn background_preference_beats_theme_background() {
        let mut p = pack("Nordic");
        p.bg_mode = Some(String::from("Color"));
        p.bg_solid = Some(0xFF22_3344);
        let mut prefs = ThemePrefs::default();
        assert_eq!(resolve(Some(&p), &prefs).bg_mode, "Color");

        prefs.bg_mode = String::from(bg::IMAGE);
        prefs.bg_image_name = String::from("TOPO.PNG");
        let r = resolve(Some(&p), &prefs);
        assert_eq!((r.bg_mode.as_str(), r.bg_image_name.as_str()), ("Image", "TOPO.PNG"));

        // Image with no file selected keeps the theme background.
        prefs.bg_image_name.clear();
        assert_eq!(resolve(Some(&p), &prefs).bg_mode, "Color");

        prefs.bg_mode = String::from(bg::GRADIENT);
        prefs.bg_grad_start = 0xFF01_0203;
        let r = resolve(Some(&p), &prefs);
        assert_eq!((r.bg_mode.as_str(), r.bg_grad_start), ("Gradient", 0xFF01_0203));
        assert!(prefs.edited());
    }

    #[test]
    fn high_contrast_override_solidifies_surfaces_but_keeps_accent() {
        let prefs = ThemePrefs {
            high_contrast: true,
            override_mask: ov::ACCENT | ov::CARD_GRADIENT,
            accent_name: String::from("Coral"),
            card_gradient: true,
            ..ThemePrefs::default()
        };
        let r = resolve(None, &prefs);
        assert!(r.high_contrast);
        assert_eq!(r.bg_deep, 0xFF00_0000);
        assert_eq!(r.card_tint, 0xFF00_0000);
        assert!(!r.card_gradient);
        assert_eq!(r.accent, 0xFFF4_3F5E);
    }

    #[test]
    fn high_contrast_pack_ignores_card_overrides() {
        let mut p = pack("High Contrast");
        p.high_contrast = Some(true);
        let prefs = ThemePrefs {
            override_mask: ov::CARD_TINT,
            card_tint: 0xCC11_2233,
            ..ThemePrefs::default()
        };
        let r = resolve(Some(&p), &prefs);
        assert_eq!(r.card_tint, 0xFF00_0000);
    }

    #[test]
    fn theme_names_are_sanitized() {
        assert_eq!(sanitize_theme_name("  My   Night \t"), Some(String::from("My Night")));
        assert_eq!(sanitize_theme_name("Café ☕"), Some(String::from("Caf")));
        assert_eq!(sanitize_theme_name("   "), None);
        let long = sanitize_theme_name("A very long theme name indeed").unwrap();
        assert!(long.len() <= MAX_THEME_NAME);
        assert!(!long.ends_with(' '));
    }

    #[test]
    fn customize_actions_set_values_and_override_bits() {
        let mut p = ThemePrefs::default();
        p.customize(Customize::Accent(3));
        assert_eq!((p.accent_name.as_str(), p.override_mask), ("Violet", ov::ACCENT));
        p.customize(Customize::CardTint(1));
        assert_eq!(p.card_tint, CARD_TINTS[1]);
        p.customize(Customize::ToggleCardGradient { currently_on: true });
        assert!(!p.card_gradient);
        assert_eq!(p.override_mask, ov::ALL);
        p.customize(Customize::BgGradient(2));
        assert_eq!((p.bg_mode.as_str(), p.bg_grad_start), ("Gradient", BG_GRADIENTS[2].0));
        p.customize(Customize::BgSolid(0));
        assert_eq!((p.bg_mode.as_str(), p.bg_solid), ("Color", BG_SOLIDS[0]));
        // Out of range: no change.
        let before = p.clone();
        p.customize(Customize::Accent(99));
        p.customize(Customize::BgSolid(99));
        assert_eq!(p, before);
        p.customize(Customize::Reset);
        assert!(!p.edited());
        assert_eq!(p.bg_mode, "Theme");
    }

    #[test]
    fn legacy_presets_map_to_packs() {
        assert_eq!(legacy_preset_to_pack("Emerald Tactical"), Some("Emerald Night"));
        assert_eq!(legacy_preset_to_pack("Daylight Crisp"), Some("Daylight Crisp"));
        assert_eq!(legacy_preset_to_pack("Custom"), None);
    }
}
