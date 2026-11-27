//! Metis Mesh OS — Bare-Metal ESP32-S3 (LILYGO T-Deck Plus) Firmware Entry Point.

#![no_std]
#![no_main]

extern crate alloc;

mod board;
mod display;
mod keyboard;
mod touch;
mod trackball;

/// Standard 256-byte ESP-IDF App Descriptor required by espflash v4 / ESP-IDF 2nd-stage bootloader.
#[repr(C)]
struct EspAppDesc {
    magic_word: u32,
    secure_version: u32,
    reserv1: [u32; 2],
    version: [u8; 32],
    project_name: [u8; 32],
    time: [u8; 16],
    date: [u8; 16],
    idf_ver: [u8; 32],
    app_elf_sha256: [u8; 32],
    min_efuse_blk_rev_full: u16,
    max_efuse_blk_rev_full: u16,
    mmu_page_size: u8,
    reserv3: [u8; 3],
    reserv2: [u32; 18],
}

#[used]
#[link_section = ".rodata_desc"]
static ESP_APP_DESC: EspAppDesc = EspAppDesc {
    magic_word: 0xABCD_5432,
    secure_version: 0,
    reserv1: [0; 2],
    version: *b"0.1.0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    project_name: *b"metis-mesh-os\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    time: *b"00:00:00\0\0\0\0\0\0\0\0",
    date: *b"2026-11-27\0\0\0\0\0\0",
    idf_ver: *b"esp-hal-0.23\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    app_elf_sha256: [0; 32],
    min_efuse_blk_rev_full: 0,
    max_efuse_blk_rev_full: 0xFFFF,
    mmu_page_size: 0,
    reserv3: [0; 3],
    reserv2: [0; 18],
};

use alloc::{format, rc::Rc};
use board::{enable_peripheral_power, Aw9364Backlight, BatteryMonitor};
use core::cell::{Cell, RefCell};
use display::{DisplayLineBuffer, EspSlintPlatform, LCD_HEIGHT, LCD_WIDTH};
use embassy_executor::Spawner;
use embassy_time::{Duration, Instant, Timer};
use esp_backtrace as _;
use esp_hal::{
    analog::adc::{Adc, AdcConfig, Attenuation},
    clock::CpuClock,
    delay::Delay,
    dma::{DmaRxBuf, DmaTxBuf},
    dma_buffers,
    gpio::{Input, Level, Output, Pin, Pull},
    i2c::master::{BusTimeout, Config as I2cConfig, I2c},
    spi::master::{Config as SpiConfig, Spi},
    time::RateExtU32,
    timer::timg::TimerGroup,
};
use esp_println::println;
use metis_mesh_ui::{
    focus::FocusController, screen_timeout::ScreenTimeout, unlock::UnlockController,
    MetisMeshWindow,
};
use mipidsi::{
    interface::SpiInterface,
    models::ST7789,
    options::{ColorInversion, Orientation, Rotation},
    Builder,
};
use slint::{
    platform::{
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
        Key, PointerEventButton, WindowEvent,
    },
    ComponentHandle, LogicalPosition, PhysicalSize, SharedString,
};
use keyboard::{cycle_backlight_mode, KEY_EVENTS};
use touch::{prepare_i2c_pins, touch_task, TouchEvent, TOUCH_EVENTS};
use trackball::{axis_task, click_task, Dir, TrackballEvent, TRACKBALL_EVENTS};

/// Translates a trackball event into Slint key events, which the UI's root key scope
/// turns into focus actions (see `ui/main.slint`):
///
/// * Steps emit arrow press/release pairs -> spatial focus navigation (unlocked only).
/// * Click emits Enter press/release -> hold-to-unlock while locked; while unlocked,
///   a tap on the focused control (dispatched by `FocusController::flush_pointer`).
fn dispatch_trackball(window: &MinimalSoftwareWindow, event: TrackballEvent) {
    let key = match event {
        TrackballEvent::Step(Dir::Up) => Key::UpArrow,
        TrackballEvent::Step(Dir::Down) => Key::DownArrow,
        TrackballEvent::Step(Dir::Left) => Key::LeftArrow,
        TrackballEvent::Step(Dir::Right) => Key::RightArrow,
        TrackballEvent::ClickDown | TrackballEvent::ClickUp => Key::Return,
    };
    let text: SharedString = key.into();
    match event {
        TrackballEvent::Step(_) => {
            window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window.dispatch_event(WindowEvent::KeyReleased { text });
        }
        TrackballEvent::ClickDown => window.dispatch_event(WindowEvent::KeyPressed { text }),
        TrackballEvent::ClickUp => window.dispatch_event(WindowEvent::KeyReleased { text }),
    }
}

/// Translates a GT911 touch event into Slint pointer events.
fn dispatch_touch(window: &MinimalSoftwareWindow, event: TouchEvent) {
    match event {
        TouchEvent::Down(x, y) => {
            window.dispatch_event(WindowEvent::PointerPressed {
                position: LogicalPosition::new(x as f32, y as f32),
                button: PointerEventButton::Left,
            });
        }
        TouchEvent::Move(x, y) => {
            window.dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(x as f32, y as f32),
            });
        }
        TouchEvent::Up(x, y) => {
            window.dispatch_event(WindowEvent::PointerReleased {
                position: LogicalPosition::new(x as f32, y as f32),
                button: PointerEventButton::Left,
            });
            window.dispatch_event(WindowEvent::PointerExited);
        }
    }
}

/// Translates a decoded Q10 keyboard byte into Slint key press/release events.
fn dispatch_key(window: &MinimalSoftwareWindow, byte: u8) {
    let text: SharedString = match byte {
        0x08 | 0x7F => Key::Backspace.into(),
        0x0D | 0x0A => Key::Return.into(),
        0x1B => Key::Escape.into(),
        0x20..=0x7E => {
            let mut buf = [0u8; 4];
            SharedString::from((byte as char).encode_utf8(&mut buf) as &str)
        }
        _ => return,
    };
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

#[esp_hal_embassy::main]
async fn main(spawner: Spawner) {
    // Printed before any HAL init so we know the image is running and can see the
    // hardware reset reason immediately.
    println!(
        "Metis Mesh OS: boot start (last reset reason: {:?})",
        esp_hal::reset::reset_reason()
    );

    #[allow(unused_mut)]
    let mut config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    // With the `psram` feature, esp_hal::init() brings up the octal PSRAM first.
    // Workaround for esp-hal 0.23.1 + ESP-IDF v6.1's 2nd-stage bootloader:
    // The bootloader leaves a leftover scratch mapping at the top of the MMU table
    // (e.g. MMU[511] = 0x00000001). esp-hal 0.23.1 scans backward from entry 511
    // to find the last mapped page, hits entry 511, computes start = 0x3E000000
    // (past the 32 MB EXTMEM window), and crashes in cache_dbus_mmu_set().
    // Invalidating all MMU entries strictly above our app's `_rodata_end` clears
    // the bootloader scratch slots so esp-hal maps PSRAM right after our DROM.
    #[cfg(feature = "psram")]
    {
        extern "C" {
            static _rodata_end: u8;
        }
        const EXTMEM_ORIGIN: u32 = 0x3C00_0000;
        const MMU_PAGE_SIZE: u32 = 0x1_0000;
        const DR_REG_MMU_TABLE: *mut u32 = 0x600C_5000 as *mut u32;
        const MMU_TABLE_LEN: usize = 512;
        const MMU_INVALID: u32 = 1 << 14;

        let rodata_end = core::ptr::addr_of!(_rodata_end) as u32;
        let first_free_page = ((rodata_end.saturating_sub(EXTMEM_ORIGIN) + MMU_PAGE_SIZE - 1)
            / MMU_PAGE_SIZE) as usize;
        let cleared = unsafe {
            let mut cleared = 0u32;
            for i in first_free_page..MMU_TABLE_LEN {
                let entry = DR_REG_MMU_TABLE.add(i).read_volatile();
                if entry != MMU_INVALID {
                    DR_REG_MMU_TABLE.add(i).write_volatile(MMU_INVALID);
                    cleared += 1;
                }
            }
            cleared
        };
        println!(
            "Metis Mesh OS: cleared {} leftover bootloader MMU entries (pages {}..512, _rodata_end=0x{:08x})",
            cleared, first_free_page, rodata_end
        );

        config.psram = esp_hal::psram::PsramConfig {
            size: esp_hal::psram::PsramSize::Size(8 * 1024 * 1024),
            ..Default::default()
        };
    }
    let peripherals = esp_hal::init(config);
    println!("Metis Mesh OS: esp_hal init OK");

    // 1. Heap for Slint + allocations. Without PSRAM the internal SRAM heap is enlarged.
    #[cfg(feature = "psram")]
    {
        esp_alloc::heap_allocator!(72 * 1024);
        esp_alloc::psram_allocator!(peripherals.PSRAM, esp_hal::psram);
        println!("Metis Mesh OS: heap ready (72 KB internal SRAM + 8 MB PSRAM)");
    }
    #[cfg(not(feature = "psram"))]
    {
        esp_alloc::heap_allocator!(128 * 1024);
        println!("Metis Mesh OS: heap ready (128 KB internal SRAM, PSRAM off)");
    }

    let delay = Delay::new();

    // 2. Drive GPIO10 (BOARD_POWERON) HIGH + 100 ms stabilization delay before
    //    touching SPI, I2C, LCD, touch, keyboard, SD, or LoRa.
    let mut board_power = Output::new(peripherals.GPIO10, Level::Low);
    enable_peripheral_power(&mut board_power, &delay);
    println!("Metis Mesh OS: BOARD_POWERON enabled (100 ms settled)");

    // 3. Initialize Embassy time driver (TIMG0).
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_hal_embassy::init(timg0.timer0);

    // 4. Keep all inactive SPI2 CS lines HIGH before initializing the bus.
    let _lora_cs = Output::new(peripherals.GPIO9, Level::High);
    let _sd_cs = Output::new(peripherals.GPIO39, Level::High);
    let lcd_cs = Output::new(peripherals.GPIO12, Level::High);
    let lcd_dc = Output::new(peripherals.GPIO11, Level::Low);

    // 5. Initialize AW9364 16-step backlight pulse driver on GPIO42.
    let backlight = Rc::new(RefCell::new(Aw9364Backlight::new(Output::new(
        peripherals.GPIO42,
        Level::Low,
    ))));
    backlight.borrow_mut().set_level(12, &delay);

    // 6. Initialize GPIO4 Battery ADC (100k/100k 1:2 divider, 11 dB attenuation).
    let mut adc1_config = AdcConfig::new();
    let mut bat_pin = adc1_config.enable_pin(peripherals.GPIO4, Attenuation::_11dB);
    let mut adc1 = Adc::new(peripherals.ADC1, adc1_config);
    let mut battery = BatteryMonitor::new();

    // 7. Initialize DMA-backed SPI2 at 40 MHz behind a shared RefCell bus so
    //    ST7789 (GPIO12), SX1262 (GPIO9), and microSD (GPIO39) can share SPI2.
    let (rx_buffer, rx_descriptors, tx_buffer, tx_descriptors) = dma_buffers!(4096);
    let dma_rx_buf = DmaRxBuf::new(rx_descriptors, rx_buffer).expect("DMA RX buf init failed");
    let dma_tx_buf = DmaTxBuf::new(tx_descriptors, tx_buffer).expect("DMA TX buf init failed");

    let spi_bus = Spi::new(
        peripherals.SPI2,
        SpiConfig::default().with_frequency(40u32.MHz()),
    )
    .expect("SPI2 init failed")
    .with_sck(peripherals.GPIO40)
    .with_mosi(peripherals.GPIO41)
    .with_miso(peripherals.GPIO38)
    .with_dma(peripherals.DMA_CH0)
    .with_buffers(dma_rx_buf, dma_tx_buf);

    let shared_spi = RefCell::new(spi_bus);
    let lcd_spi_dev = embedded_hal_bus::spi::RefCellDevice::new_no_delay(&shared_spi, lcd_cs)
        .expect("LCD SPI device init failed");
    let mut di_buf = [0u8; 512];
    let di = SpiInterface::new(lcd_spi_dev, lcd_dc, &mut di_buf);

    let mut lcd = Builder::new(ST7789, di)
        .display_size(LCD_HEIGHT as u16, LCD_WIDTH as u16)
        .orientation(Orientation::new().rotate(Rotation::Deg90))
        .invert_colors(ColorInversion::Inverted)
        .init(&mut delay.clone())
        .expect("ST7789 init failed");

    println!("Metis Mesh OS: ST7789 320x240 initialized @ 40 MHz DMA SPI2");

    // 8. Mount Slint MinimalSoftwareWindow and MetisMeshWindow.
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    window.set_size(PhysicalSize::new(LCD_WIDTH as u32, LCD_HEIGHT as u32));
    slint::platform::set_platform(alloc::boxed::Box::new(EspSlintPlatform::new(window.clone())))
        .expect("Slint platform set failed");

    let ui = MetisMeshWindow::new().expect("MetisMeshWindow init failed");
    let focus = FocusController::attach(&ui);
    let unlock = UnlockController::attach(&ui);

    // Wire brightness slider -> AW9364 GPIO42 16-step pulse driver.
    let saved_brightness = Rc::new(Cell::new(12u8));
    {
        let backlight = backlight.clone();
        let saved_brightness = saved_brightness.clone();
        ui.on_brightness_changed(move |step| {
            let level = step.clamp(0, 16) as u8;
            if level > 0 {
                saved_brightness.set(level);
            }
            backlight.borrow_mut().set_level(level, &delay);
        });
    }

    // Wire Quick Settings KB Light tile -> Q10 keyboard backlight policy (AUTO / ON / OFF).
    {
        let ui_weak = ui.as_weak();
        ui.on_cycle_kb_light(move || {
            let mode = cycle_backlight_mode();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_kb_light_label(SharedString::from(mode.label()));
            }
        });
    }

    // Trackball: four direction lines (active-low, pull-ups) and the centre click.
    // Device-calibrated screen mapping (inverted on both axes, WADAMESH ROT_270).
    let tb_axes = [
        (Input::new(peripherals.GPIO15.degrade(), Pull::Up), Dir::Down),  // UP line
        (Input::new(peripherals.GPIO3.degrade(), Pull::Up), Dir::Up),     // DOWN line
        (Input::new(peripherals.GPIO2.degrade(), Pull::Up), Dir::Right),  // LEFT line
        (Input::new(peripherals.GPIO1.degrade(), Pull::Up), Dir::Left),   // RIGHT line
    ];
    for (pin, dir) in tb_axes {
        if spawner.spawn(axis_task(pin, dir)).is_err() {
            println!("Metis Mesh OS: trackball axis {:?} task spawn failed", dir);
        }
    }
    let tb_click = Input::new(peripherals.GPIO0.degrade(), Pull::Up);
    if spawner.spawn(click_task(tb_click)).is_err() {
        println!("Metis Mesh OS: trackball click task spawn failed");
    }

    // Shared I2C0 bus (SDA = GPIO18, SCL = GPIO8, 100 kHz) for GT911 touch + T-Deck keyboard.
    // BusCycles(20) (~26 ms on ESP32-S3) gives the keyboard's ESP32-C3 room to clock-stretch.
    let mut i2c_sda = peripherals.GPIO18.degrade();
    let mut i2c_scl = peripherals.GPIO8.degrade();
    prepare_i2c_pins(&mut i2c_sda, &mut i2c_scl, &delay);
    let mut i2c_cfg = I2cConfig::default();
    i2c_cfg.frequency = 100u32.kHz();
    i2c_cfg.timeout = BusTimeout::BusCycles(20);
    match I2c::new(peripherals.I2C0, i2c_cfg) {
        Ok(i2c) => {
            let i2c = i2c.with_sda(i2c_sda).with_scl(i2c_scl).into_async();
            if spawner.spawn(touch_task(i2c)).is_err() {
                println!("Metis Mesh OS: GT911 touch task spawn failed");
            }
        }
        Err(e) => println!("Metis Mesh OS: I2C0 init failed: {:?}", e),
    }

    let mut line_buffer = DisplayLineBuffer::new(&mut lcd);
    let mut last_bat_poll = Instant::now();
    let mut steps_total: u32 = 0;
    let mut clicks_total: u32 = 0;
    let mut last_tb_report = Instant::now();
    let mut screen_timeout = ScreenTimeout::new(Instant::now().as_millis());

    println!("Metis Mesh OS: Slint UI mounted, entering render loop");

    loop {
        let now_ms = Instant::now().as_millis();

        // Drain GT911 touch events into the Slint window. A real touch clears any
        // lingering trackball focus ring so touch and trackball never fight.
        while let Ok(event) = TOUCH_EVENTS.try_receive() {
            if screen_timeout.record_activity(now_ms) {
                backlight
                    .borrow_mut()
                    .set_level(saved_brightness.get().max(1), &delay);
                ui.set_screen_asleep(false);
                println!("Metis Mesh OS: wake from screen timeout (touch)");
                continue;
            }
            if matches!(event, TouchEvent::Down(_, _)) {
                focus.clear_focus();
            }
            dispatch_touch(&window, event);
        }

        // Drain Q10 keyboard events into the Slint window.
        while let Ok(key) = KEY_EVENTS.try_receive() {
            if screen_timeout.record_activity(now_ms) {
                backlight
                    .borrow_mut()
                    .set_level(saved_brightness.get().max(1), &delay);
                ui.set_screen_asleep(false);
                println!("Metis Mesh OS: wake from screen timeout (keyboard)");
                continue;
            }
            dispatch_key(&window, key);
        }

        // Drain trackball events into the Slint window. Steps are not logged
        // individually (USB serial output would stall the render loop).
        while let Ok(event) = TRACKBALL_EVENTS.try_receive() {
            if screen_timeout.record_activity(now_ms) {
                backlight
                    .borrow_mut()
                    .set_level(saved_brightness.get().max(1), &delay);
                ui.set_screen_asleep(false);
                println!("Metis Mesh OS: wake from screen timeout (trackball)");
                continue;
            }
            match event {
                TrackballEvent::Step(_) => steps_total = steps_total.wrapping_add(1),
                TrackballEvent::ClickDown => {
                    clicks_total = clicks_total.wrapping_add(1);
                    println!("Metis Mesh OS: trackball click #{}", clicks_total);
                }
                TrackballEvent::ClickUp => {}
            }
            dispatch_trackball(&window, event);
        }

        // Screen idle timeout -> blackout backlight + auto-lock if enabled in Settings.
        if screen_timeout.tick(now_ms, ui.get_screen_timeout_idx(), ui.get_booting()) {
            backlight.borrow_mut().set_level(0, &delay);
            ui.set_screen_asleep(true);
            let auto_lock = ui.get_lock_when_screen_off();
            if auto_lock {
                ui.set_locked(true);
                ui.set_shade_open(false);
                ui.set_drawer_open(false);
                focus.clear_focus();
            }
            println!(
                "Metis Mesh OS: screen timeout -> asleep (locked={})",
                auto_lock
            );
        }
        if last_tb_report.elapsed() >= Duration::from_secs(5) {
            last_tb_report = Instant::now();
            let dropped = trackball::DROPPED_EVENTS.load(core::sync::atomic::Ordering::Relaxed);
            println!(
                "Metis Mesh OS: trackball steps={} clicks={} dropped={}",
                steps_total, clicks_total, dropped
            );
        }

        // Poll GPIO4 Battery ADC every 5 seconds (12-bit raw -> approx mV at 11 dB).
        if last_bat_poll.elapsed() >= Duration::from_secs(5) {
            last_bat_poll = Instant::now();
            if let Ok(raw) = nb::block!(adc1.read_oneshot(&mut bat_pin)) {
                // ESP32-S3 11 dB full-scale ~3100 mV across 4095 counts
                let adc_mv = (raw as u32 * 3100) / 4095;
                let (bat_mv, pct) = battery.update(adc_mv);
                ui.set_battery_raw_pct(pct as i32);
                ui.set_battery_v(SharedString::from(format!(
                    "{}.{:02} V",
                    bat_mv / 1000,
                    (bat_mv % 1000) / 10
                )));
            }
        }

        // Synthetic focus taps go through dispatch here, outside any Slint callback.
        focus.flush_pointer(ui.window());
        let now_ms = Instant::now().as_millis();
        unlock.tick(&ui, now_ms);
        focus.tick(&ui, now_ms);

        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|renderer| {
            renderer.render_by_line(&mut line_buffer);
        });
        Timer::after(Duration::from_millis(16)).await;
    }
}
