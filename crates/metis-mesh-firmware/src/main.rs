//! Metis Mesh OS — Bare-Metal ESP32-S3 (LILYGO T-Deck Plus) Firmware Entry Point.

#![no_std]
#![no_main]

extern crate alloc;

mod audio;
mod backup;
mod board;
mod display;
mod history;
mod installer;
mod keyboard;
mod sd;
mod storage;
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
use display::{DisplayFrameBuffer, EspSlintPlatform, LCD_HEIGHT, LCD_WIDTH};
use embassy_executor::Spawner;
use embassy_time::{Duration, Instant, Timer};
use embedded_graphics_core::{
    draw_target::DrawTarget,
    pixelcolor::Rgb565,
    prelude::RgbColor,
};
use esp_backtrace as _;
use esp_hal::{
    analog::adc::{Adc, AdcConfig, Attenuation},
    clock::CpuClock,
    delay::Delay,
    dma::{DmaRxBuf, DmaTxBuf},
    dma_buffers,
    gpio::{Input, Level, Output, Pin, Pull},
    i2c::master::{BusTimeout, Config as I2cConfig, I2c},
    i2s::master::{DataFormat, I2s, Standard},
    rng::Rng,
    spi::master::{Config as SpiConfig, Spi},
    time::RateExtU32,
    timer::timg::TimerGroup,
};
use esp_println::println;
use metis_mesh_ui::{
    focus::FocusController, screen_timeout::ScreenTimeout, unlock::UnlockController,
    AppShortcut, MetisMeshWindow,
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
    Color, ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, SharedString, VecModel,
};
use keyboard::{backlight_mode, cycle_backlight_mode, set_backlight_mode, KEY_EVENTS};
use backup::BackupFailure;
use installer::{BootAction, Install, InstallFailure, Step};
use metis_mesh_core::audio::{AudioPrefs, Cue, SAMPLE_RATE_HZ};
use metis_mesh_core::ota::Notice;
use metis_mesh_core::settings::{Settings, SettingsDebouncer};
use metis_mesh_ui::passphrase::{self as passphrase_ui, EntrySlot, Purpose, QueueSlot};
use metis_mesh_ui::settings_bridge::{apply_settings, read_settings};
use storage::{load_settings, save_settings, InternalFlash, SettingsLoad};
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

/// Translates a decoded Q10 keyboard byte into Slint key press/release events. Returns
/// `false` for bytes that map to no key, so the caller does not click for them.
fn dispatch_key(window: &MinimalSoftwareWindow, byte: u8) -> bool {
    let text: SharedString = match byte {
        0x08 | 0x7F => Key::Backspace.into(),
        0x0D | 0x0A => Key::Return.into(),
        0x1B => Key::Escape.into(),
        0x20..=0x7E => {
            let mut buf = [0u8; 4];
            SharedString::from((byte as char).encode_utf8(&mut buf) as &str)
        }
        _ => return false,
    };
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
    true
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
    let sd_cs = Output::new(peripherals.GPIO39, Level::High);
    let lcd_cs = Output::new(peripherals.GPIO12, Level::High);
    let lcd_dc = Output::new(peripherals.GPIO11, Level::Low);

    // 5. Initialize AW9364 16-step backlight pulse driver on GPIO42.
    //    Keep the backlight OFF until ST7789 GRAM is cleared and the first boot
    //    frame is drawn, so stale pixels from before reset never flash on screen.
    let backlight = Rc::new(RefCell::new(Aw9364Backlight::new(Output::new(
        peripherals.GPIO42,
        Level::Low,
    ))));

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
    // Allocate the 4 KB SPI display chunk buffer on the heap (PSRAM/SRAM) so it
    // does not inflate `async fn main`'s Embassy task arena footprint.
    let mut di_buf = alloc::vec![0u8; 4096].into_boxed_slice();
    let di = SpiInterface::new(lcd_spi_dev, lcd_dc, &mut di_buf);

    let mut lcd = Builder::new(ST7789, di)
        .display_size(LCD_HEIGHT as u16, LCD_WIDTH as u16)
        .orientation(Orientation::new().rotate(Rotation::Deg90))
        .invert_colors(ColorInversion::Inverted)
        .init(&mut delay.clone())
        .expect("ST7789 init failed");
    // Wipe any leftover frame from ST7789 GRAM before the backlight is enabled.
    let _ = lcd.clear(Rgb565::BLACK);

    println!("Metis Mesh OS: ST7789 320x240 initialized @ 40 MHz DMA SPI2");

    // 8. Mount Slint MinimalSoftwareWindow and MetisMeshWindow.
    //    ReusedBuffer enables Slint dirty-rectangle tracking against our PSRAM framebuffer.
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    window.set_size(PhysicalSize::new(LCD_WIDTH as u32, LCD_HEIGHT as u32));
    slint::platform::set_platform(alloc::boxed::Box::new(EspSlintPlatform::new(window.clone())))
        .expect("Slint platform set failed");

    let ui = MetisMeshWindow::new().expect("MetisMeshWindow init failed");
    let mut frame_buffer = DisplayFrameBuffer::new(&mut lcd);
    let focus = FocusController::attach(&ui);
    let unlock = UnlockController::attach(&ui);

    // 8b. Restore persisted settings before the first frame so the boot screen never
    //     flashes default values. Corrupt records are rewritten; newer-image records are
    //     left alone (see storage::SettingsLoad).
    let mut kv = InternalFlash::new();
    let load = load_settings(&mut kv);
    let rewrite_defaults = matches!(load, SettingsLoad::Recovered(_));
    match &load {
        SettingsLoad::Loaded(_) => println!("Metis Mesh OS: settings restored from flash"),
        SettingsLoad::FirstBoot(_) => println!("Metis Mesh OS: no saved settings, using defaults"),
        SettingsLoad::Recovered(_) => println!("Metis Mesh OS: settings recovered to defaults"),
        SettingsLoad::NewerImage { version, .. } => println!(
            "Metis Mesh OS: settings are from image v{version}, using defaults (not overwritten)"
        ),
    }
    let loaded = load.into_settings();
    apply_settings(&ui, &loaded);
    populate_app_shortcuts(&ui, &loaded.pinned_apps);
    set_backlight_mode(loaded.kb_backlight.into());

    // Push the first opaque boot frame into ST7789 GRAM, then light the panel once.
    ui.set_boot_status(SharedString::from("Checking firmware..."));
    slint::platform::update_timers_and_animations();
    window.draw_if_needed(|renderer| {
        frame_buffer.render_and_flush(renderer);
    });
    backlight.borrow_mut().set_level(loaded.brightness, &delay);

    audio::set_prefs(AudioPrefs::from_settings(&loaded));

    // Debounced writer: UI changes are snapshotted every 250 ms and written once they
    // settle for 1 s, so a slider drag costs one flash erase instead of dozens.
    let mut settings_debouncer = SettingsDebouncer::new(loaded.clone(), 1000);
    if rewrite_defaults {
        match save_settings(&mut kv, &loaded) {
            Ok(()) => settings_debouncer.on_saved(),
            Err(_) => println!("Metis Mesh OS: could not rewrite recovered settings; will retry"),
        }
    }
    let mut last_settings_check = Instant::now();

    // 8c. Firmware boot check: starts or cancels a trial, and rolls back a firmware that keeps
    //     failing to reach the lock screen. Runs before the first frame (see installer.rs).
    let mut boot_state = match installer::evaluate_boot(&mut kv) {
        BootAction::Continue(state) => state,
        BootAction::RebootAfterRollback => {
            println!("Metis Mesh OS: restarting into the previous firmware");
            restart();
        }
    };
    if installer::FIRMWARE_PUBLIC_KEY.is_none() {
        ui.set_firmware_installable(false);
        ui.set_firmware_status(SharedString::from(
            "This build has no firmware signing key, so installs are off.",
        ));
    } else if boot_state.trial_seq.is_some() {
        ui.set_firmware_status(SharedString::from(
            "New firmware is starting. It is confirmed once the lock screen appears.",
        ));
    }
    if let Some(blocker) = boot_state.install_blocker {
        println!("Metis Mesh OS: installs are off this boot ({blocker:?})");
    }

    // Wire brightness slider -> AW9364 GPIO42 16-step pulse driver.
    let saved_brightness = Rc::new(Cell::new(loaded.brightness));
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

    // Encrypted backups. The callbacks only open the passphrase overlay and collect keys;
    // the PBKDF2 work runs later in the render loop (see `pending_backup` below), so a
    // slow derivation never happens inside a Slint callback.
    let passphrase: Rc<EntrySlot> = Rc::new(RefCell::new(None));
    let pending_backup: Rc<QueueSlot> = Rc::new(RefCell::new(None));
    {
        let ui_weak = ui.as_weak();
        let slot = passphrase.clone();
        ui.on_export_backup_sd(move || {
            if let Some(ui) = ui_weak.upgrade() {
                passphrase_ui::open(&ui, &slot, Purpose::Export);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let slot = passphrase.clone();
        ui.on_import_backup_sd(move || {
            if let Some(ui) = ui_weak.upgrade() {
                passphrase_ui::open(&ui, &slot, Purpose::Import);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let slot = passphrase.clone();
        ui.on_passphrase_char(move |text| {
            if let Some(ui) = ui_weak.upgrade() {
                passphrase_ui::type_text(&ui, &slot, text.as_str());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let slot = passphrase.clone();
        ui.on_passphrase_backspace(move || {
            if let Some(ui) = ui_weak.upgrade() {
                passphrase_ui::backspace(&ui, &slot);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let slot = passphrase.clone();
        ui.on_passphrase_cancel(move || {
            if let Some(ui) = ui_weak.upgrade() {
                passphrase_ui::close(&ui, &slot);
                ui.set_backup_status(SharedString::from("Backup cancelled."));
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let slot = passphrase.clone();
        let queue = pending_backup.clone();
        ui.on_passphrase_submit(move || {
            if let Some(ui) = ui_weak.upgrade() {
                passphrase_ui::submit(&ui, &slot, &queue);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let saved_brightness = saved_brightness.clone();
        let backlight = backlight.clone();
        ui.on_factory_reset_requested(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let defaults = Settings::default();
            apply_settings(&ui, &defaults);
            set_backlight_mode(defaults.kb_backlight.into());
            saved_brightness.set(defaults.brightness);
            backlight.borrow_mut().set_level(defaults.brightness, &delay);
            // The debounced writer persists the defaults within about a second.
            ui.set_backup_status(SharedString::from("Factory defaults restored."));
        });
    }

    // Trackball: four direction lines (active-low, pull-ups) and the centre click.
    // Device-calibrated screen mapping (inverted on both axes, WADAMESH ROT_270).
    ui.set_boot_status(SharedString::from("Starting input & audio..."));
    slint::platform::update_timers_and_animations();
    window.draw_if_needed(|renderer| {
        frame_buffer.render_and_flush(renderer);
    });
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

    // Speaker: I2S0 on the MAX98357A (WS = GPIO5, BCK = GPIO7, DOUT = GPIO6), 16 kHz stereo
    // 16-bit, DMA channel 1 (SPI2 uses channel 0). Chimes and key clicks are queued by
    // `audio::play` and streamed by `audio_task`. A failed init only silences the speaker.
    {
        let (rx_descriptors, tx_descriptors) = esp_hal::dma_descriptors!(64, 4096);
        let i2s = I2s::new(
            peripherals.I2S0,
            Standard::Philips,
            DataFormat::Data16Channel16,
            SAMPLE_RATE_HZ.Hz(),
            peripherals.DMA_CH1,
            rx_descriptors,
            tx_descriptors,
        )
        .into_async();
        let i2s_tx = i2s
            .i2s_tx
            .with_bclk(peripherals.GPIO7)
            .with_ws(peripherals.GPIO5)
            .with_dout(peripherals.GPIO6)
            .build();
        if spawner.spawn(audio::audio_task(i2s_tx)).is_err() {
            println!("Metis Mesh OS: audio task spawn failed (speaker silent)");
        }
    }

    // microSD on the shared SPI2 bus. A missing or failing card is not fatal: the device
    // runs from internal flash and the UI reports the card as absent.
    ui.set_boot_status(SharedString::from("Mounting microSD..."));
    slint::platform::update_timers_and_animations();
    window.draw_if_needed(|renderer| {
        frame_buffer.render_and_flush(renderer);
    });
    let mut sd = match sd::SdService::new(&shared_spi, sd_cs) {
        Ok(service) => Some(service),
        Err(e) => {
            println!("Metis Mesh OS: microSD service unavailable ({:?})", e);
            None
        }
    };
    ui.set_sd_card_mounted(false);
    // Salt and nonce source for backups. Plain RNG (not TRNG): see backup::export.
    let mut rng = Rng::new(peripherals.RNG);

    // Firmware install: the Settings button only raises a flag. The job itself runs in the
    // main loop, where the SD card and flash are owned.
    let install_requested = Rc::new(Cell::new(false));
    {
        let install_requested = install_requested.clone();
        ui.on_install_firmware(move || install_requested.set(true));
    }
    let mut installer_job: Option<Install> = None;
    let mut confirm_retry_at_ms: u64 = 0;
    let mut last_sd_poll = Instant::now();
    let mut last_history_write = Instant::now();

    let mut last_bat_poll = Instant::now();
    let mut steps_total: u32 = 0;
    let mut clicks_total: u32 = 0;
    let mut last_tb_report = Instant::now();
    let mut screen_timeout = ScreenTimeout::new(Instant::now().as_millis());
    ui.set_boot_status(SharedString::from("Ready"));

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
            if dispatch_key(&window, key) {
                // Non-blocking and gated by settings (DND, volume, key click toggle).
                audio::play(Cue::KeyClick);
            }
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

        // microSD heartbeat: mounts a newly inserted card, drops a removed one.
        if last_sd_poll.elapsed() >= Duration::from_secs(3) {
            last_sd_poll = Instant::now();
            if let Some(service) = sd.as_mut() {
                match service.poll() {
                    sd::SdEvent::Mounted => {
                        println!(
                            "Metis Mesh OS: microSD mounted ({} MB)",
                            service.capacity_bytes() / (1024 * 1024)
                        );
                        ui.set_sd_card_mounted(true);
                        // Fill the Battery Stats overlay from the card's history.
                        match history::load(service) {
                            Ok(samples) => {
                                let summary = history::summarize(&samples);
                                ui.set_battery_line_path(SharedString::from(summary.graph));
                                ui.set_battery_awake_cycles(summary.stats.awake_cycles as i32);
                                ui.set_battery_screen_on_pct(i32::from(summary.stats.screen_on_pct));
                                ui.set_battery_sleep_pct(i32::from(summary.stats.sleep_pct));
                                println!(
                                    "Metis Mesh OS: battery history loaded ({} samples)",
                                    summary.samples
                                );
                            }
                            Err(e) => println!("Metis Mesh OS: battery history unreadable ({:?})", e),
                        }
                    }
                    sd::SdEvent::Removed => {
                        println!("Metis Mesh OS: microSD removed");
                        ui.set_sd_card_mounted(false);
                    }
                    sd::SdEvent::NoChange => {}
                }
            }
        }

        // Battery history: one sample every 10 minutes while a card is mounted.
        if last_history_write.elapsed() >= history::SAMPLE_INTERVAL {
            if let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) {
                last_history_write = Instant::now();
                let sample = metis_mesh_core::battery::BatterySample {
                    pct: ui.get_battery_pct().clamp(0, 100) as u8,
                    // No charger-detect input is wired in this build; see SPEC section 4.
                    charging: false,
                    // The firmware does not enter deep sleep, so it is always awake here.
                    awake: true,
                    screen_on: !ui.get_screen_asleep(),
                };
                match history::record(service, sample) {
                    Ok(discarded) if discarded > 0 => println!(
                        "Metis Mesh OS: battery history appended (recovered {discarded} torn bytes)"
                    ),
                    Ok(_) => {}
                    Err(e) => println!("Metis Mesh OS: battery history write failed ({:?})", e),
                }
            }
        }

        // Persist settings changes (debounced, see SettingsDebouncer above).
        if last_settings_check.elapsed() >= Duration::from_millis(250) {
            last_settings_check = Instant::now();
            let snapshot = read_settings(&ui, backlight_mode().into());
            audio::set_prefs(AudioPrefs::from_settings(&snapshot));
            let now = Instant::now().as_millis();
            if let Some(to_save) = settings_debouncer.observe(now, &snapshot) {
                if save_settings(&mut kv, &to_save).is_ok() {
                    settings_debouncer.on_saved();
                }
            }
        }

        // Synthetic focus taps go through dispatch here, outside any Slint callback.
        focus.flush_pointer(ui.window());
        let now_ms = Instant::now().as_millis();
        unlock.tick(&ui, now_ms);
        focus.tick(&ui, now_ms);

        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|renderer| {
            frame_buffer.render_and_flush(renderer);
        });

        // Passphrase-protected backup work. It starts one frame after the "Working" state
        // was queued, so the user sees it before the device blocks for the KDF.
        if let Some(op) = passphrase_ui::take_ready(&pending_backup) {
            let status = match op.purpose() {
                Purpose::Export => match sd.as_mut() {
                    Some(service) => {
                        let snapshot = read_settings(&ui, backlight_mode().into());
                        match backup::export(service, &snapshot, op.passphrase(), &mut rng) {
                            Ok(name) => {
                                println!("Metis Mesh OS: settings backup written ({name})");
                                format!("Backup saved as {name}.")
                            }
                            Err(e) => {
                                println!("Metis Mesh OS: settings backup failed ({:?})", e);
                                e.message()
                            }
                        }
                    }
                    None => BackupFailure::NoCard.message(),
                },
                Purpose::Import => match sd.as_mut() {
                    Some(service) => match backup::import(service, op.passphrase()) {
                        Ok((name, restored)) => {
                            // Apply only after the file has authenticated and decoded.
                            apply_settings(&ui, &restored);
                            set_backlight_mode(restored.kb_backlight.into());
                            saved_brightness.set(restored.brightness);
                            backlight.borrow_mut().set_level(restored.brightness, &delay);
                            println!("Metis Mesh OS: settings restored from {name}");
                            format!("Restored settings from {name}.")
                        }
                        Err(e) => {
                            println!("Metis Mesh OS: settings restore failed ({:?})", e);
                            e.message()
                        }
                    },
                    None => BackupFailure::NoCard.message(),
                },
            };
            passphrase_ui::finish(&ui, op, &status);
        }

        // Firmware install: start when requested (one at a time), then one frame per tick.
        if install_requested.replace(false) && installer_job.is_none() {
            match sd.as_mut() {
                Some(service) => match Install::start(service, &boot_state) {
                    Ok(job) => {
                        installer_job = Some(job);
                        ui.set_firmware_progress(0.0);
                        ui.set_firmware_status(SharedString::from(
                            "Verifying the signature. Keep the device powered on.",
                        ));
                        println!("Metis Mesh OS: firmware install started");
                    }
                    Err(failure) => {
                        println!("Metis Mesh OS: firmware install not started ({failure:?})");
                        ui.set_firmware_status(SharedString::from(failure.message()));
                    }
                },
                None => ui.set_firmware_status(SharedString::from(InstallFailure::NoCard.message())),
            }
        }
        if let Some(job) = installer_job.as_mut() {
            let step = match sd.as_mut() {
                Some(service) => job.step(service, &mut kv),
                None => Step::Failed(InstallFailure::Card),
            };
            match step {
                Step::Working(percent) => ui.set_firmware_progress(f32::from(percent)),
                Step::Installed => {
                    ui.set_firmware_progress(100.0);
                    ui.set_firmware_status(SharedString::from(
                        "Firmware written and verified. Restarting...",
                    ));
                    println!("Metis Mesh OS: restarting into the new firmware");
                    Timer::after(Duration::from_millis(300)).await;
                    restart();
                }
                Step::Failed(failure) => {
                    installer_job = None;
                    ui.set_firmware_progress(-1.0);
                    ui.set_firmware_status(SharedString::from(failure.message()));
                    show_toast(&ui, "error", "Install stopped", failure.message());
                }
            }
        }

        // Once the lock screen is up, the device is usable, so a trial firmware is confirmed.
        // A failed confirm is retried every 10 s; the trial simply stays open meanwhile.
        if boot_state.trial_seq.is_some()
            && !ui.get_booting()
            && ui.get_locked()
            && now_ms >= confirm_retry_at_ms
        {
            match installer::confirm_trial(&mut kv, &boot_state.choice) {
                Ok(()) => {
                    boot_state.trial_seq = None;
                    boot_state.install_blocker = None;
                    ui.set_firmware_status(SharedString::from("New firmware confirmed."));
                }
                Err(failure) => {
                    println!("Metis Mesh OS: firmware confirm failed ({failure:?}); retrying");
                    confirm_retry_at_ms = now_ms + 10_000;
                }
            }
        }

        // Tell the user once, after the lock screen is up, that a rollback happened.
        if boot_state.notice == Notice::RolledBack && !ui.get_booting() && ui.get_locked() {
            boot_state.notice = Notice::None;
            ui.set_firmware_status(SharedString::from(
                "The last update did not start, so the previous firmware is running.",
            ));
            show_toast(
                &ui,
                "warn",
                "Update rolled back",
                "The new firmware did not reach the lock screen, so the previous one is running.",
            );
        }

        Timer::after(Duration::from_millis(16)).await;
    }
}

/// Restarts the device. `esp_hal::reset::software_reset` returns `()` in esp-hal 0.23, so the
/// spin loop makes the diverging type explicit for the callers.
fn restart() -> ! {
    esp_hal::reset::software_reset();
    loop {
        core::hint::spin_loop();
    }
}

fn populate_app_shortcuts(ui: &MetisMeshWindow, pinned_ids: &[alloc::string::String]) {
    const MAX_PINNED_APPS: usize = 8;
    let rgb = |hex: u32| {
        Color::from_rgb_u8(
            ((hex >> 16) & 0xFF) as u8,
            ((hex >> 8) & 0xFF) as u8,
            (hex & 0xFF) as u8,
        )
    };
    let is_pinned = |id: &str| pinned_ids.iter().any(|p| p == id);
    let all = Rc::new(RefCell::new(alloc::vec![
        AppShortcut { id: "chat".into(), label: "Chat".into(), glyph: "✉".into(), accent: rgb(0x34D399), badge: 0, pinned: is_pinned("chat") },
        AppShortcut { id: "contacts".into(), label: "Contacts".into(), glyph: "☺".into(), accent: rgb(0xA78BFA), badge: 0, pinned: is_pinned("contacts") },
        AppShortcut { id: "map".into(), label: "Map".into(), glyph: "◎".into(), accent: rgb(0xFBBF24), badge: 0, pinned: is_pinned("map") },
        AppShortcut { id: "mentions".into(), label: "Mentions".into(), glyph: "@".into(), accent: rgb(0xF59E0B), badge: 0, pinned: is_pinned("mentions") },
        AppShortcut { id: "advertise".into(), label: "Advertise".into(), glyph: "▲".into(), accent: rgb(0xF97316), badge: 0, pinned: is_pinned("advertise") },
        AppShortcut { id: "signal".into(), label: "Signal".into(), glyph: "▂".into(), accent: rgb(0x22C55E), badge: 0, pinned: is_pinned("signal") },
        AppShortcut { id: "discover".into(), label: "Discover".into(), glyph: "◉".into(), accent: rgb(0x2DD4BF), badge: 0, pinned: is_pinned("discover") },
        AppShortcut { id: "spectrum".into(), label: "Spectrum".into(), glyph: "≋".into(), accent: rgb(0xEC4899), badge: 0, pinned: is_pinned("spectrum") },
        AppShortcut { id: "terminal".into(), label: "Terminal".into(), glyph: ">".into(), accent: rgb(0x38BDF8), badge: 0, pinned: is_pinned("terminal") },
        AppShortcut { id: "airtime".into(), label: "Airtime".into(), glyph: "◷".into(), accent: rgb(0x818CF8), badge: 0, pinned: is_pinned("airtime") },
        AppShortcut { id: "gps".into(), label: "GPS".into(), glyph: "✦".into(), accent: rgb(0x34D399), badge: 0, pinned: is_pinned("gps") },
        AppShortcut { id: "transfer".into(), label: "Transfer".into(), glyph: "⇅".into(), accent: rgb(0x38BDF8), badge: 0, pinned: is_pinned("transfer") },
        AppShortcut { id: "files".into(), label: "SD Files".into(), glyph: "▤".into(), accent: rgb(0xFBBF24), badge: 0, pinned: is_pinned("files") },
        AppShortcut { id: "settings".into(), label: "Settings".into(), glyph: "⚙".into(), accent: rgb(0x94A3B8), badge: 0, pinned: is_pinned("settings") },
    ]));

    let sync = |ui: &MetisMeshWindow, apps: &[AppShortcut]| {
        let pinned: alloc::vec::Vec<AppShortcut> = apps
            .iter()
            .filter(|a| a.pinned)
            .take(MAX_PINNED_APPS)
            .cloned()
            .collect();
        ui.set_pinned_count(pinned.len() as i32);
        ui.set_pinned_apps(ModelRc::new(VecModel::from(pinned)));
        ui.set_apps(ModelRc::new(VecModel::from(apps.to_vec())));
    };

    sync(ui, &all.borrow());

    let ui_weak = ui.as_weak();
    let all_cb = all.clone();
    ui.on_toggle_pin_app(move |id| {
        let Some(ui) = ui_weak.upgrade() else { return };
        let mut apps = all_cb.borrow_mut();
        let current_pinned = apps.iter().filter(|a| a.pinned).count();
        if let Some(app) = apps.iter_mut().find(|a| a.id == id) {
            if app.pinned {
                app.pinned = false;
            } else if current_pinned < MAX_PINNED_APPS {
                app.pinned = true;
            }
        }
        let pinned: alloc::vec::Vec<AppShortcut> = apps
            .iter()
            .filter(|a| a.pinned)
            .take(MAX_PINNED_APPS)
            .cloned()
            .collect();
        ui.set_pinned_count(pinned.len() as i32);
        ui.set_pinned_apps(ModelRc::new(VecModel::from(pinned)));
        ui.set_apps(ModelRc::new(VecModel::from(apps.clone())));
    });
}

/// Shows a message in the standard toast overlay.
fn show_toast(ui: &MetisMeshWindow, kind: &str, title: &str, message: &str) {
    ui.set_toast_kind(SharedString::from(kind));
    ui.set_toast_title(SharedString::from(title));
    ui.set_toast_message(SharedString::from(message));
    ui.set_toast_visible(true);
}
