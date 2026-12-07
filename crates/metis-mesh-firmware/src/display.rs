//! ST7789 320x240 landscape display bridge for Slint's `MinimalSoftwareWindow`.
//!
//! Uses a full-screen RGB565 framebuffer (150 KB in Octal PSRAM) paired with
//! `RepaintBufferType::ReusedBuffer`, so Slint only redraws dirty rectangles
//! and each dirty rectangle is pushed to the ST7789 in a single contiguous
//! 40 MHz DMA burst instead of 240 per-scanline SPI transactions.

extern crate alloc;

use alloc::{boxed::Box, rc::Rc, vec};
use embedded_graphics_core::{
    pixelcolor::{raw::RawU16, Rgb565},
    prelude::*,
    primitives::Rectangle,
};
use metis_mesh_ui::MetisMeshWindow;
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, Rgb565Pixel, SoftwareRenderer,
};
use slint::{ModelRc, SharedString, VecModel};

pub const LCD_WIDTH: usize = 320;
pub const LCD_HEIGHT: usize = 240;

/// Full-screen PSRAM framebuffer that flushes only Slint's dirty rectangles
/// in single contiguous DMA bursts to any `DrawTarget<Color = Rgb565>`.
pub struct DisplayFrameBuffer<'a, D> {
    pub display: &'a mut D,
    pub fb: Box<[Rgb565Pixel]>,
}

impl<'a, D> DisplayFrameBuffer<'a, D>
where
    D: DrawTarget<Color = Rgb565>,
{
    pub fn new(display: &'a mut D) -> Self {
        Self {
            display,
            fb: vec![Rgb565Pixel(0); LCD_WIDTH * LCD_HEIGHT].into_boxed_slice(),
        }
    }

    /// Renders dirty regions into the PSRAM framebuffer and flushes each
    /// dirty rectangle to the display in one contiguous burst.
    pub fn render_and_flush(&mut self, renderer: &SoftwareRenderer) {
        let dirty = renderer.render(&mut self.fb, LCD_WIDTH);
        for (origin, size) in dirty.iter() {
            let x0 = (origin.x.max(0) as usize).min(LCD_WIDTH);
            let y0 = (origin.y.max(0) as usize).min(LCD_HEIGHT);
            let w = (size.width as usize).min(LCD_WIDTH - x0);
            let h = (size.height as usize).min(LCD_HEIGHT - y0);
            if w == 0 || h == 0 {
                continue;
            }
            let area = Rectangle::new(
                Point::new(x0 as i32, y0 as i32),
                Size::new(w as u32, h as u32),
            );
            let fb = &self.fb;
            let pixels = (y0..y0 + h).flat_map(move |row| {
                let start = row * LCD_WIDTH + x0;
                fb[start..start + w]
                    .iter()
                    .map(|px| Rgb565::from(RawU16::new(px.0)))
            });
            let _ = self.display.fill_contiguous(&area, pixels);
        }
    }
}

/// Minimal `slint::platform::Platform` implementation backed by `embassy_time::Instant`.
pub struct EspSlintPlatform {
    window: Rc<MinimalSoftwareWindow>,
}

impl EspSlintPlatform {
    pub fn new(window: Rc<MinimalSoftwareWindow>) -> Self {
        Self { window }
    }
}

impl slint::platform::Platform for EspSlintPlatform {
    fn create_window_adapter(
        &self,
    ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> core::time::Duration {
        let micros = embassy_time::Instant::now().as_micros();
        core::time::Duration::from_micros(micros)
    }
}

/// Holds the 9 built-in full-color emojis (flash is nearly full; each embedded
/// glyph costs ~1.7 KB) plus an optional WADAMESH `emoji.pack` loaded from microSD
/// into the T-Deck's 8 MB PSRAM, which provides the full Twemoji set.
pub struct EmojiRegistry {
    pub(crate) builtins: alloc::vec::Vec<(u32, metis_mesh_ui::EmojiPickerEntry)>,
    pub(crate) pack: Option<metis_mesh_core::emoji_pack::EmojiPack>,
    empty_image_model: core::cell::RefCell<Option<ModelRc<slint::Image>>>,
    empty_composer_runs: core::cell::RefCell<Option<ModelRc<metis_mesh_ui::ComposerRun>>>,
}

impl EmojiRegistry {
    pub fn from_ui(ui: &MetisMeshWindow) -> Self {
        use slint::Model;
        let model = ui.get_builtin_emojis();
        let mut builtins = alloc::vec::Vec::with_capacity(model.row_count());
        for i in 0..model.row_count() {
            if let Some(entry) = model.row_data(i) {
                if let Some(key) = metis_mesh_core::emoji_pack::lead_key_for_str(entry.ch.as_str()) {
                    builtins.push((key, entry));
                }
            }
        }
        Self {
            builtins,
            pack: None,
            empty_image_model: core::cell::RefCell::new(None),
            empty_composer_runs: core::cell::RefCell::new(None),
        }
    }

    fn cached_empty_images(&self) -> ModelRc<slint::Image> {
        let mut slot = self.empty_image_model.borrow_mut();
        if slot.is_none() {
            *slot = Some(ModelRc::new(VecModel::default()));
        }
        slot.as_ref().unwrap().clone()
    }

    pub fn composer_runs_model(
        &self,
        runs: alloc::vec::Vec<metis_mesh_ui::ComposerRun>,
    ) -> ModelRc<metis_mesh_ui::ComposerRun> {
        if runs.is_empty() {
            let mut slot = self.empty_composer_runs.borrow_mut();
            if slot.is_none() {
                *slot = Some(ModelRc::new(VecModel::default()));
            }
            slot.as_ref().unwrap().clone()
        } else {
            ModelRc::new(VecModel::from(runs))
        }
    }

    pub fn has_pack(&self) -> bool {
        self.pack.is_some()
    }

    pub fn set_pack(&mut self, pack: metis_mesh_core::emoji_pack::EmojiPack) {
        self.pack = Some(pack);
    }

    /// Drops the loaded Market/SD pack and falls back to the built-in reaction set.
    pub fn clear_pack(&mut self) {
        self.pack = None;
    }

    pub fn lookup_image(&self, key: u32) -> Option<slint::Image> {
        if let Some(pack) = &self.pack {
            if let Some((px, rgba)) = pack.decode_rgba8(key) {
                let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    &rgba,
                    px as u32,
                    px as u32,
                );
                return Some(slint::Image::from_rgba8(buf));
            }
        }
        self.builtins
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, entry)| entry.icon.clone())
    }

    /// Splits `input` into plain display text and full-color `slint::Image` bitmaps.
    /// If `fallback_on_missing` is true and an emoji-only message had no matching artwork,
    /// substitutes the built-in 😊 glyph so the bubble is not blank (and avoids a raw
    /// `[emoji]` label when `emoji.pack` is missing).
    pub fn resolve_text(
        &self,
        input: &str,
        fallback_on_missing: bool,
    ) -> (alloc::string::String, ModelRc<slint::Image>) {
        // U+1F60A SMILING FACE WITH SMILING EYES — always in `builtin-emojis`.
        const HAPPY_FACE_KEY: u32 = 0x1F_60A;
        let split = metis_mesh_core::emoji::split_emoji_keys(input);
        let mut imgs: alloc::vec::Vec<slint::Image> = alloc::vec::Vec::new();
        let mut missing = 0usize;
        for &key in &split.keys {
            if let Some(img) = self.lookup_image(key) {
                imgs.push(img);
            } else {
                missing += 1;
            }
        }
        let text = split.text;
        if fallback_on_missing && text.is_empty() && imgs.is_empty() && missing > 0 {
            if let Some(img) = self.lookup_image(HAPPY_FACE_KEY) {
                imgs.push(img);
            }
        }
        let images = if imgs.is_empty() {
            self.cached_empty_images()
        } else {
            ModelRc::new(VecModel::from(imgs))
        };
        (text, images)
    }

    /// Converts `input` into ordered inline [`metis_mesh_ui::ComposerRun`]s so text and
    /// full-color emojis render strictly inline in exact typing order.
    pub fn to_composer_runs(&self, input: &str) -> alloc::vec::Vec<metis_mesh_ui::ComposerRun> {
        let runs = metis_mesh_core::emoji::split_emoji_runs(input);
        let mut out = alloc::vec::Vec::with_capacity(runs.len());
        for r in runs {
            match r {
                metis_mesh_core::emoji::EmojiRun::Text(t) => {
                    // Split out trailing spaces so Slint's Text layout doesn't collapse them
                    // and every spacebar press visibly advances the cursor caret.
                    let trimmed_end = t.trim_end_matches(' ');
                    let trailing_spaces = t.len() - trimmed_end.len();
                    if !trimmed_end.is_empty() {
                        out.push(metis_mesh_ui::ComposerRun {
                            is_emoji: false,
                            text: SharedString::from(trimmed_end),
                            icon: slint::Image::default(),
                        });
                    }
                    for _ in 0..trailing_spaces {
                        out.push(metis_mesh_ui::ComposerRun {
                            is_emoji: false,
                            text: SharedString::from(" "),
                            icon: slint::Image::default(),
                        });
                    }
                }
                metis_mesh_core::emoji::EmojiRun::Emoji(key) => {
                    if let Some(icon) = self.lookup_image(key) {
                        out.push(metis_mesh_ui::ComposerRun {
                            is_emoji: true,
                            text: SharedString::new(),
                            icon,
                        });
                    }
                }
            }
        }
        out
    }

    /// Returns picker items for `cat` (`-1` = built-in Quick emojis; `0..=10` = `emoji.pack` category).
    pub fn picker_entries(&self, cat: i32) -> alloc::vec::Vec<metis_mesh_ui::EmojiPickerEntry> {
        if cat < 0 {
            return self.builtins.iter().map(|(_, e)| e.clone()).collect();
        }
        let Some(pack) = &self.pack else {
            return self.builtins.iter().map(|(_, e)| e.clone()).collect();
        };
        let items = pack.picker_items(Some(cat as u8), 64);
        let mut out = alloc::vec::Vec::with_capacity(items.len());
        for item in items {
            if let Some(icon) = self.lookup_image(item.key) {
                out.push(metis_mesh_ui::EmojiPickerEntry {
                    ch: SharedString::from(item.utf8.as_str()),
                    icon,
                });
            }
        }
        if out.is_empty() {
            return self.builtins.iter().map(|(_, e)| e.clone()).collect();
        }
        out
    }
}
