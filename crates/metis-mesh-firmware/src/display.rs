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
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, Rgb565Pixel, SoftwareRenderer,
};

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
