//! ST7789 320x240 landscape display bridge for Slint's `MinimalSoftwareWindow`.

extern crate alloc;

use alloc::rc::Rc;
use embedded_graphics_core::{
    pixelcolor::{raw::RawU16, Rgb565},
    prelude::*,
    primitives::Rectangle,
};
use slint::platform::software_renderer::{LineBufferProvider, MinimalSoftwareWindow, Rgb565Pixel};

pub const LCD_WIDTH: usize = 320;
pub const LCD_HEIGHT: usize = 240;

/// Line-by-line software renderer target that pushes dirty scanlines to any
/// `DrawTarget<Color = Rgb565>` (such as `mipidsi::Display` over 40 MHz SPI2).
pub struct DisplayLineBuffer<'a, D> {
    pub display: &'a mut D,
    pub line_buf: [Rgb565Pixel; LCD_WIDTH],
}

impl<'a, D> DisplayLineBuffer<'a, D> {
    pub fn new(display: &'a mut D) -> Self {
        Self {
            display,
            line_buf: [Rgb565Pixel(0); LCD_WIDTH],
        }
    }
}

impl<D> LineBufferProvider for &mut DisplayLineBuffer<'_, D>
where
    D: DrawTarget<Color = Rgb565>,
{
    type TargetPixel = Rgb565Pixel;

    fn process_line(
        &mut self,
        line: usize,
        range: core::ops::Range<usize>,
        render_fn: impl FnOnce(&mut [Self::TargetPixel]),
    ) {
        let slice = &mut self.line_buf[range.clone()];
        render_fn(slice);

        let area = Rectangle::new(
            Point::new(range.start as i32, line as i32),
            Size::new(range.len() as u32, 1),
        );
        let _ = self
            .display
            .fill_contiguous(&area, slice.iter().map(|px| Rgb565::from(RawU16::new(px.0))));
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
