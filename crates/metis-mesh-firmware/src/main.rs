//! Metis Mesh OS — Bare-Metal ESP32-S3 (LILYGO T-Deck Plus) Firmware Entry Point.

#![no_std]
#![no_main]

extern crate alloc;

mod admin;
mod audio;
mod backup;
mod board;
mod display;
mod files;
mod flash_fs;
mod gps;
mod history;
mod installer;
mod keyboard;
mod apps;
mod maps;
mod net_market;
mod packs;
mod radio;
mod sd;
mod storage;
mod touch;
mod trackball;
mod wireless;

// Standard 256-byte ESP-IDF App Descriptor placed in `.flash.appdesc` (at 0x3c000020),
// required by esp-hal 1.x's `linkall.x` and the ESP-IDF 2nd-stage bootloader.
esp_bootloader_esp_idf::esp_app_desc!();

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
    analog::adc::{Adc, AdcCalCurve, AdcConfig, Attenuation},
    clock::CpuClock,
    delay::Delay,
    dma::{DmaRxBuf, DmaTxBuf},
    dma_buffers,
    gpio::{Input, Level, Output, Pin, Pull},
    i2c::master::{BusTimeout, Config as I2cConfig, I2c},
    i2s::master::{DataFormat, I2s, TdmConfig},
    rng::Rng,
    spi::master::{Config as SpiConfig, Spi},
    time::Rate,
    timer::timg::TimerGroup,
    uart::{Config as UartConfig, Uart},
};
use esp_println::println;
use metis_mesh_ui::{
    focus::FocusController, screen_timeout::ScreenTimeout, unlock::UnlockController,
    AppShortcut, BleDeviceItem, MetisMeshWindow, WifiNetworkItem,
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
use installer::{BootAction, Install, InstallFailure, Step};
use metis_mesh_core::audio::{AudioPrefs, Cue, SAMPLE_RATE_HZ};
use metis_mesh_core::avatar::{accent_rgb, accent_rgb_for_name, avatar_glyph};
use metis_mesh_core::gps::{format_date_long, format_time_hm, parse_tz_offset_secs, GpsFix};
use flash_fs::InitOutcome;
use metis_mesh_core::bonds;
use metis_mesh_core::companion::{ChannelSlot, CompanionSnapshot};
use metis_mesh_core::identity::{bytes_to_hex_upper, NodeIdentity};
use metis_mesh_core::meshcore::{
    preset_for_location, ChannelSecret, DedupCache, GroupMessage, NodeAdvert, NodeDiscoverReq,
    NodeDiscoverResp, NodeRole, Packet, PayloadType, RadioConfig, RouteType, DISCOVER_TYPE_ALL,
    DISCOVER_TYPE_REPEATER, MAX_PACKET_LEN,
};
use metis_mesh_core::ota::Notice;
use metis_mesh_core::records::{StoredChannel, StoredContact, StoredMessage};
use metis_mesh_core::settings::{csv_contains_id, csv_set_id, Settings, SettingsDebouncer};
use metis_mesh_ui::pack_bridge::{apply_lang_pack, apply_theme_pack};
use metis_mesh_ui::passphrase::{self as passphrase_ui, EntrySlot, Purpose, QueueSlot};
use metis_mesh_ui::settings_bridge::{apply_settings, read_settings};
use metis_mesh_ui::{
    ContactItem, ConversationItem, DiscoveredNode, MessageItem, PktGraphPoint, RxHeardEntry,
    SdEntry,
};
use radio::Sx1262Radio;
use storage::{
    load_channels, load_emoji_pack_flash, load_identity, load_settings, peek_emoji_pack_flash,
    save_channels, save_emoji_pack_flash, save_identity, save_settings, ContactStore,
    InternalFlash, MessageStore, SettingsLoad,
};
use touch::{
    prepare_i2c_pins, touch_task, TouchEvent, INPUT_BRINGUP_DONE, TOUCH_EVENTS,
};

/// Boot readiness rail bits (`boot-svc-mask` on the Slint root).
const BOOT_SVC_STORAGE: i32 = 1 << 0;
const BOOT_SVC_INPUT: i32 = 1 << 1;
const BOOT_SVC_SD: i32 = 1 << 2;
const BOOT_SVC_LORA: i32 = 1 << 3;
const BOOT_SVC_GNSS: i32 = 1 << 4;

#[inline]
fn boot_svc_mark(ui: &MetisMeshWindow, bit: i32, status: &str) {
    let prev = ui.get_boot_svc_mask();
    let next = prev | bit;
    if next != prev {
        ui.set_boot_svc_mask(next);
        println!("Metis Mesh OS: boot rail mask {:#04x} → {:#04x} ({status})", prev, next);
    }
    if !status.is_empty() {
        ui.set_boot_status(SharedString::from(status));
    }
}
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
    // Word-delete marker from the keyboard hold-repeat: Ctrl+Backspace is
    // Slint TextInput's delete-previous-word shortcut, so synthesize the
    // modifier press around a Backspace press.
    if byte == keyboard::KEY_WORD_BACKSPACE {
        let ctrl: SharedString = Key::Control.into();
        let backspace: SharedString = Key::Backspace.into();
        window.dispatch_event(WindowEvent::KeyPressed { text: ctrl.clone() });
        window.dispatch_event(WindowEvent::KeyPressed {
            text: backspace.clone(),
        });
        window.dispatch_event(WindowEvent::KeyReleased { text: backspace });
        window.dispatch_event(WindowEvent::KeyReleased { text: ctrl });
        return true;
    }
    let text: SharedString = match byte {
        0x08 | 0x7F => Key::Backspace.into(),
        0x0D | 0x0A => Key::Return.into(),
        0x1B => Key::Escape.into(),
        0x20..=0x7E => {
            let mut buf = [0u8; 4];
            SharedString::from((byte as char).encode_utf8(&mut buf) as &str)
        }
        other => {
            println!("Metis Mesh OS: raw Q10 key byte 0x{:02X} (ignored)", other);
            return false;
        }
    };
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
    true
}

#[esp_rtos::main]
async fn main(spawner: Spawner) {
    // Printed before any HAL init so we know the image is running and can see the
    // hardware reset reason immediately.
    println!(
        "Metis Mesh OS: boot start (last reset reason: {:?})",
        esp_hal::system::reset_reason()
    );

    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    // PSRAM is brought up explicitly by `esp_alloc::psram_allocator!` below (esp-hal 1.x
    // skips the bootloader's top scratch MMU entry natively, and linkall.x maps .text after
    // .rodata in EXTMEM, so we must NOT invalidate MMU entries above `_rodata_end`).
    let peripherals = esp_hal::init(config);
    let rtc = esp_hal::rtc_cntl::Rtc::new(peripherals.RTC_TIMER);
    println!("Metis Mesh OS: esp_hal init OK");

    // 1. Heap for Slint + esp-wifi.
    //    Register 8 MB PSRAM FIRST so general Slint/Rust/emoji allocations go to PSRAM,
    //    leaving the 112 KB internal SRAM region free for `esp-wifi` (Wi-Fi + BLE coex
    //    calls `alloc_caps(MemoryCapability::Internal)` and crashes if internal RAM is full).
    #[cfg(feature = "psram")]
    {
        esp_alloc::psram_allocator!(
            peripherals.PSRAM,
            esp_hal::psram,
            esp_hal::psram::PsramConfig {
                size: esp_hal::psram::PsramSize::Size(8 * 1024 * 1024),
                ..Default::default()
            }
        );
        esp_alloc::heap_allocator!(size: 112 * 1024);
        println!("Metis Mesh OS: heap ready (8 MB PSRAM primary + 112 KB internal SRAM)");
    }
    #[cfg(not(feature = "psram"))]
    {
        esp_alloc::heap_allocator!(size: 128 * 1024);
        println!("Metis Mesh OS: heap ready (128 KB internal SRAM, PSRAM off)");
    }

    let delay = Delay::new();

    // 2. Drive GPIO10 (BOARD_POWERON) HIGH + 100 ms stabilization delay before
    //    touching SPI, I2C, LCD, touch, keyboard, SD, or LoRa.
    let mut board_power = Output::new(peripherals.GPIO10, Level::Low, esp_hal::gpio::OutputConfig::default());
    enable_peripheral_power(&mut board_power, &delay);
    println!("Metis Mesh OS: BOARD_POWERON enabled (100 ms settled)");

    // 3. Initialize Embassy time driver (TIMG0).
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    // esp-rtos owns the Embassy time driver, the scheduler, and the radio's RTOS hooks.
    esp_rtos::start(timg0.timer0, peripherals.FROM_CPU_INTR0);

    // 4. Keep all inactive SPI2 CS lines HIGH before initializing the bus.
    let lora_cs = Output::new(peripherals.GPIO9, Level::High, esp_hal::gpio::OutputConfig::default());
    let sd_cs = Output::new(peripherals.GPIO39, Level::High, esp_hal::gpio::OutputConfig::default());
    let lcd_cs = Output::new(peripherals.GPIO12, Level::High, esp_hal::gpio::OutputConfig::default());
    let lcd_dc = Output::new(peripherals.GPIO11, Level::Low, esp_hal::gpio::OutputConfig::default());

    // 5. Initialize AW9364 16-step backlight pulse driver on GPIO42.
    //    Keep the backlight OFF until ST7789 GRAM is cleared and the first boot
    //    frame is drawn, so stale pixels from before reset never flash on screen.
    let backlight = Rc::new(RefCell::new(Aw9364Backlight::new(Output::new(
        peripherals.GPIO42,
        Level::Low,
        esp_hal::gpio::OutputConfig::default(),
    ))));

    // 6. Initialize GPIO4 Battery ADC (100k/100k 1:2 divider, 11 dB attenuation,
    //    factory eFuse curve calibration -> calibrated mV directly).
    let mut adc1_config = AdcConfig::new();
    let mut bat_pin = adc1_config
        .enable_pin_with_cal::<_, AdcCalCurve<esp_hal::peripherals::ADC1>>(
            peripherals.GPIO4,
            Attenuation::_11dB,
        );
    let mut adc1 = Adc::new(peripherals.ADC1, adc1_config);
    let mut battery = BatteryMonitor::new();
    // Charging is inferred from the battery voltage trend (no charger status pin on this board).
    let mut charge_detector = metis_mesh_core::battery::ChargeDetector::new();

    // 7. Initialize DMA-backed SPI2 at 40 MHz behind a shared RefCell bus so
    //    ST7789 (GPIO12), SX1262 (GPIO9), and microSD (GPIO39) can share SPI2.
    let (rx_buffer, rx_descriptors, tx_buffer, tx_descriptors) = dma_buffers!(4096);
    let dma_rx_buf = DmaRxBuf::new(aligned_dma(rx_descriptors), aligned_dma(rx_buffer))
        .expect("DMA RX buf init failed");
    let dma_tx_buf = DmaTxBuf::new(aligned_dma(tx_descriptors), aligned_dma(tx_buffer))
        .expect("DMA TX buf init failed");

    let spi_bus = Spi::new(
        peripherals.SPI2,
        SpiConfig::default().with_frequency(Rate::from_mhz(40)),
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
    // Internal LittleFS volume (`/flash`): battery history, backups and the Files app live here
    // so they work without a microSD card. Formatted on first use.
    // The marker separates "blank, first boot" from "was valid, now damaged": only the first
    // is formatted automatically. A damaged volume is left untouched and reported instead.
    let mut flash_fs = flash_fs::open_flash_fs();
    let fs_marker = storage::fs_marker_present(&mut kv);
    match flash_fs.init(fs_marker) {
        Ok(InitOutcome::Formatted) => {
            storage::set_fs_marker(&mut kv);
            println!("Metis Mesh OS: internal storage formatted (first boot)");
            packs::seed_builtin_packs(&mut flash_fs);
            apps::seed_builtin_apps(&mut flash_fs);
        }
        Ok(InitOutcome::Mounted { needs_marker }) => {
            if needs_marker {
                storage::set_fs_marker(&mut kv);
            }
            println!("Metis Mesh OS: internal storage mounted");
            packs::seed_builtin_packs(&mut flash_fs);
            apps::seed_builtin_apps(&mut flash_fs);
        }
        Err(e) => {
            // Nothing was erased. Battery history and backups fall back to the microSD card
            // when it is enabled, and the Files app offers a repair action (user-confirmed).
            println!("Metis Mesh OS: internal storage unavailable ({:?}); not formatted", e);
            ui.set_flash_unavailable(true);
            let body = match e {
                flash_fs::FsError::Corrupt => "Storage is damaged and was left untouched.",
                _ => "Internal storage could not be mounted.",
            };
            show_toast(&ui, "error", "Internal Storage", body);
        }
    }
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
    {
        let lang_names = packs::list_lang_packs(&mut flash_fs);
        let theme_names = packs::list_theme_packs(&mut flash_fs);
        let lang_model: alloc::vec::Vec<SharedString> = lang_names
            .iter()
            .map(|n| SharedString::from(n.as_str()))
            .collect();
        let theme_model: alloc::vec::Vec<SharedString> = theme_names
            .iter()
            .map(|n| SharedString::from(n.as_str()))
            .collect();
        ui.set_installed_lang_packs(ModelRc::new(VecModel::from(lang_model)));
        ui.set_installed_theme_packs(ModelRc::new(VecModel::from(theme_model)));
        let active_lang = packs::load_lang_pack(&mut flash_fs, &loaded.language);
        apply_lang_pack(&ui, active_lang.as_ref());
        let active_theme = packs::load_theme_pack(&mut flash_fs, &loaded.theme_pack);
        apply_theme_pack(&ui, active_theme.as_ref());
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_cycle_theme_pack(move || {
            use slint::Model;
            let Some(ui) = ui_weak.upgrade() else { return; };
            let cur = ui.get_theme_pack();
            let model = ui.get_installed_theme_packs();
            let count = model.row_count();
            if count == 0 {
                ui.set_theme_pack(SharedString::from(""));
                return;
            }
            if cur.is_empty() {
                if let Some(first) = model.row_data(0) {
                    ui.set_theme_pack(first);
                }
                return;
            }
            for i in 0..count {
                if model.row_data(i).as_ref() == Some(&cur) {
                    if i + 1 < count {
                        if let Some(next) = model.row_data(i + 1) {
                            ui.set_theme_pack(next);
                        }
                    } else {
                        ui.set_theme_pack(SharedString::from(""));
                    }
                    return;
                }
            }
            ui.set_theme_pack(SharedString::from(""));
        });
    }
    let mut last_language = loaded.language.clone();
    let mut last_theme_pack = loaded.theme_pack.clone();
    let launcher_apps = populate_app_shortcuts(&ui, &loaded.pinned_apps);
    set_backlight_mode(loaded.kb_backlight.into());

    // Push the first opaque boot frame into ST7789 GRAM, then light the panel once.
    // Storage (LittleFS + settings) is already up — first rail bit can light immediately.
    boot_svc_mark(&ui, BOOT_SVC_STORAGE, "Checking firmware...");
    slint::platform::update_timers_and_animations();
    window.draw_if_needed(|renderer| {
        frame_buffer.render_and_flush(renderer);
    });
    backlight.borrow_mut().set_level(loaded.brightness, &delay);

    audio::set_prefs(AudioPrefs::from_settings(&loaded));
    focus.set_scroll_speed(loaded.trackball_scroll_speed);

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
    // Peer being claimed while the ClaimAdmin passphrase overlay is open.
    let claim_target: Rc<Cell<Option<[u8; 32]>>> = Rc::new(Cell::new(None));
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
        let claim_target = claim_target.clone();
        ui.on_passphrase_cancel(move || {
            if let Some(ui) = ui_weak.upgrade() {
                passphrase_ui::close(&ui, &slot);
                if claim_target.take().is_none() {
                    ui.set_backup_status(SharedString::from("Backup cancelled."));
                }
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
        (Input::new(peripherals.GPIO15.degrade(), esp_hal::gpio::InputConfig::default().with_pull(Pull::Up)), Dir::Down),  // UP line
        (Input::new(peripherals.GPIO3.degrade(), esp_hal::gpio::InputConfig::default().with_pull(Pull::Up)), Dir::Up),     // DOWN line
        (Input::new(peripherals.GPIO2.degrade(), esp_hal::gpio::InputConfig::default().with_pull(Pull::Up)), Dir::Right),  // LEFT line
        (Input::new(peripherals.GPIO1.degrade(), esp_hal::gpio::InputConfig::default().with_pull(Pull::Up)), Dir::Left),   // RIGHT line
    ];
    for (pin, dir) in tb_axes {
        spawn_logged(&spawner, axis_task(pin, dir), "trackball axis");
    }
    let tb_click = Input::new(peripherals.GPIO0.degrade(), esp_hal::gpio::InputConfig::default().with_pull(Pull::Up));
    spawn_logged(&spawner, click_task(tb_click), "trackball click");

    // Shared I2C0 bus (SDA = GPIO18, SCL = GPIO8, 100 kHz) for GT911 touch + T-Deck keyboard.
    // BusCycles(20) (~26 ms on ESP32-S3) gives the keyboard's ESP32-C3 room to clock-stretch.
    let mut i2c_sda = peripherals.GPIO18.degrade();
    let mut i2c_scl = peripherals.GPIO8.degrade();
    prepare_i2c_pins(&mut i2c_sda, &mut i2c_scl, &delay);
    let i2c_cfg = I2cConfig::default()
        .with_frequency(Rate::from_khz(100))
        .with_timeout(BusTimeout::BusCycles(20));
    match I2c::new(peripherals.I2C0, i2c_cfg) {
        Ok(i2c) => {
            let i2c = i2c.with_sda(i2c_sda).with_scl(i2c_scl).into_async();
            spawn_logged(&spawner, touch_task(i2c), "GT911 touch");
        }
        Err(e) => {
            println!("Metis Mesh OS: I2C0 init failed: {:?}", e);
            // No bus → input probes cannot run; settle the rail bit.
            INPUT_BRINGUP_DONE.store(true, core::sync::atomic::Ordering::Release);
        }
    }

    // Speaker: I2S0 on the MAX98357A (WS = GPIO5, BCK = GPIO7, DOUT = GPIO6), 16 kHz stereo
    // 16-bit, DMA channel 1 (SPI2 uses channel 0). Chimes and key clicks are queued by
    // `audio::play` and streamed by `audio_task`. A failed init only silences the speaker.
    {
        let i2s_config = TdmConfig::new_tdm_philips()
            .with_sample_rate(Rate::from_hz(SAMPLE_RATE_HZ))
            .with_data_format(DataFormat::Data16Channel16);
        match I2s::new(peripherals.I2S0, peripherals.DMA_CH1, i2s_config) {
            Ok(i2s) => {
                let i2s_tx = i2s
                    .into_async()
                    .i2s_tx
                    .with_bclk(peripherals.GPIO7)
                    .with_ws(peripherals.GPIO5)
                    .with_dout(peripherals.GPIO6)
                    .build();
                // DMA-visible buffer for the speaker stream (internal RAM, see `dma_buffers!`).
                let (_rx_buffer, _rx_descriptors, audio_buffer, audio_descriptors) =
                    esp_hal::dma_buffers!(audio::WRITE_BYTES);
                match DmaTxBuf::new(aligned_dma(audio_descriptors), aligned_dma(audio_buffer)) {
                    Ok(dma_buf) => spawn_logged(&spawner, audio::audio_task(i2s_tx, dma_buf), "audio"),
                    Err(e) => println!("Metis Mesh OS: audio DMA buffer failed ({e:?}), speaker silent"),
                }
            }
            Err(e) => println!("Metis Mesh OS: I2S0 init failed ({e:?}), speaker silent"),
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
    ui.set_sd_used_pct(0);
    ui.set_sd_used_label(SharedString::from("0 B"));
    ui.set_sd_free_label(SharedString::from("Not inserted"));
    ui.set_sd_total_label(SharedString::from("No microSD card"));
    publish_flash_usage(&ui, &mut flash_fs);

    // Files app: one browser over internal storage (`/flash`, LittleFS) and the microSD card
    // (`/sd`). Taps queue an action here and the main loop performs it, so no SD or flash work
    // runs inside a Slint callback.
    enum FileAction {
        OpenPath(alloc::string::String),
        NavigateUp,
        OpenDir(i32),
        DeleteEntry(i32),
        RenameEntry(i32, alloc::string::String),
        FormatCard,
        FormatFlash,
    }
    let pending_file_action: Rc<RefCell<Option<FileAction>>> = Rc::new(RefCell::new(None));
    let mut current_files_path = alloc::string::String::from("/flash");
    let mut current_listing: alloc::vec::Vec<files::Listed> = alloc::vec::Vec::new();
    // Formatting blocks. It is set by the action, then runs after that frame is drawn so the
    // progress overlay is on screen first.
    let mut format_card_next = false;
    let mut format_flash_next = false;
    {
        let pending = pending_file_action.clone();
        ui.on_sd_open_explorer(move |path| {
            *pending.borrow_mut() = Some(FileAction::OpenPath(alloc::string::String::from(
                path.as_str(),
            )));
        });
    }
    {
        let pending = pending_file_action.clone();
        ui.on_sd_navigate_up(move || {
            *pending.borrow_mut() = Some(FileAction::NavigateUp);
        });
    }
    {
        let pending = pending_file_action.clone();
        ui.on_sd_open_dir(move |id| {
            *pending.borrow_mut() = Some(FileAction::OpenDir(id));
        });
    }
    {
        let pending = pending_file_action.clone();
        ui.on_sd_delete_entry(move |id| {
            *pending.borrow_mut() = Some(FileAction::DeleteEntry(id));
        });
    }
    {
        let pending = pending_file_action.clone();
        ui.on_sd_rename_entry(move |id, name| {
            *pending.borrow_mut() = Some(FileAction::RenameEntry(
                id,
                alloc::string::String::from(name.as_str()),
            ));
        });
    }

    // Metis Market & .mapp runtime host callbacks (handled out-of-line in `apps::handle_action`).
    let pending_market_action: Rc<RefCell<Option<apps::MarketAction>>> =
        Rc::new(RefCell::new(None));
    let mut market_rt = apps::MarketRuntime::new(&mut flash_fs, sd.as_mut());
    market_rt.sync_models(&ui, sd.as_ref().is_some_and(|s| s.is_mounted()));
    apps::sync_drawer_apps(&ui, &launcher_apps, &market_rt.installed);
    {
        let p = pending_market_action.clone();
        ui.on_market_refresh(move || { *p.borrow_mut() = Some(apps::MarketAction::Refresh); });
    }
    {
        let p = pending_market_action.clone();
        ui.on_market_category_changed(move |cat| {
            *p.borrow_mut() = Some(apps::MarketAction::SetCategory(alloc::string::String::from(cat.as_str())));
        });
    }
    {
        let p = pending_market_action.clone();
        ui.on_market_launch_app(move |id| {
            *p.borrow_mut() = Some(apps::MarketAction::Launch(alloc::string::String::from(id.as_str())));
        });
    }
    {
        let p = pending_market_action.clone();
        ui.on_market_close_app(move || { *p.borrow_mut() = Some(apps::MarketAction::Close); });
    }
    {
        let p = pending_market_action.clone();
        ui.on_market_app_action(move |act| { *p.borrow_mut() = Some(apps::MarketAction::AppEvent(act)); });
    }
    {
        let p = pending_market_action.clone();
        ui.on_market_install_sideload(move |file| {
            *p.borrow_mut() = Some(apps::MarketAction::InstallSideload(alloc::string::String::from(file.as_str())));
        });
    }
    {
        let p = pending_market_action.clone();
        ui.on_market_install_online(move |id| {
            *p.borrow_mut() = Some(apps::MarketAction::InstallOnline(alloc::string::String::from(id.as_str())));
        });
    }
    {
        let p = pending_market_action.clone();
        ui.on_market_remove_app(move |id| {
            *p.borrow_mut() = Some(apps::MarketAction::Remove(alloc::string::String::from(id.as_str())));
        });
    }
    {
        let p = pending_market_action.clone();
        ui.on_market_move_app(move |id| {
            *p.borrow_mut() = Some(apps::MarketAction::Move(alloc::string::String::from(id.as_str())));
        });
    }
    {
        let pending = pending_file_action.clone();
        ui.on_sd_format_card(move || {
            *pending.borrow_mut() = Some(FileAction::FormatCard);
        });
    }
    {
        let pending = pending_file_action.clone();
        ui.on_format_flash_storage(move || {
            *pending.borrow_mut() = Some(FileAction::FormatFlash);
        });
    }
    // Salt and nonce source for backups and first-boot Ed25519 identity generation.
    let mut rng = Rng::new();

    // Spawn the 2.4 GHz radio tasks. Both are lazy: no radio is brought up until Wi-Fi or
    // Bluetooth is enabled, so the idle power draw and heap use stay at zero.
    spawn_logged(&spawner, wireless::wifi_task(peripherals.WIFI), "Wi-Fi");
    spawn_logged(&spawner, wireless::ble_task(peripherals.BT), "BLE");

    // Wire Settings > Connections callbacks directly to the non-blocking wireless command queue.
    {
        let ui_weak = ui.as_weak();
        ui.on_wifi_scan(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_wifi_scanning(true);
            }
            wireless::send_cmd(wireless::WirelessCmd::WifiScan);
        });
    }
    // Stage manually entered Wi-Fi credentials until the radio confirms a
    // successful connection so a typo or failed attempt never poisons saved
    // Quick Settings auto-connect credentials.
    let pending_wifi_pass: Rc<RefCell<Option<alloc::string::String>>> =
        Rc::new(RefCell::new(None));
    {
        let ui_weak = ui.as_weak();
        let pending_pass = pending_wifi_pass.clone();
        ui.on_wifi_connect(move |ssid, pass| {
            *pending_pass.borrow_mut() = Some(alloc::string::String::from(pass.as_str()));
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_wifi_status(SharedString::from(format!("Connecting to {ssid}…").as_str()));
            }
            wireless::send_cmd(wireless::WirelessCmd::WifiConnect {
                ssid: alloc::string::String::from(ssid.as_str()),
                passphrase: alloc::string::String::from(pass.as_str()),
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let pending_pass = pending_wifi_pass.clone();
        ui.on_wifi_disconnect(move || {
            *pending_pass.borrow_mut() = None;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_wifi_ssid(SharedString::from(""));
                ui.set_wifi_saved_passphrase(SharedString::from(""));
                ui.set_wifi_status(SharedString::from("Disconnected"));
            }
            wireless::send_cmd(wireless::WirelessCmd::WifiDisconnect);
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_bt_scan(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_bt_scanning(true);
            }
            wireless::send_cmd(wireless::WirelessCmd::BtScan);
        });
    }
    {
        // Drops every stored BLE bond; the wireless task persists the empty table through
        // `BtBondsChanged`, which refreshes the bond count in the UI.
        ui.on_bt_forget(move || {
            wireless::send_cmd(wireless::WirelessCmd::ForgetBonds);
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_bt_pair(move |name, _pin| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_bt_status(SharedString::from(format!("Selected: {name}").as_str()));
                show_toast(
                    &ui,
                    "info",
                    "Bluetooth LE",
                    &format!("Advertising for {name}"),
                );
            }
        });
    }

    // Honor persisted Wi-Fi / BLE settings on boot (both default false, so nothing powers up
    // unless the user explicitly left them enabled).
    let mut last_wifi_on = loaded.wifi_on;
    let mut last_bt_on = loaded.bt_on;
    let mut last_bt_companion = loaded.bt_companion_ble;
    if last_wifi_on {
        wireless::send_cmd(wireless::WirelessCmd::SetWifiEnabled {
            enabled: true,
            saved_ssid: loaded.wifi_ssid.clone(),
            saved_passphrase: loaded.wifi_passphrase.clone(),
        });
    }

    // Persistent Ed25519 node identity in internal flash (`kv` partition, no SD needed).
    let identity = match load_identity(&mut kv) {
        Some(id) => {
            println!("Metis Mesh OS: node identity loaded ({})", id.public_key_short_hex());
            id
        }
        None => {
            let mut seed = [0u8; 32];
            rng.read(&mut seed);
            let id = NodeIdentity::from_seed(seed);
            match save_identity(&mut kv, &id) {
                Ok(()) => println!(
                    "Metis Mesh OS: generated & saved new node identity ({})",
                    id.public_key_short_hex()
                ),
                Err(e) => println!("Metis Mesh OS: generated node identity but save failed ({e:?})"),
            }
            id
        }
    };
    ui.set_public_key(SharedString::from(identity.public_key_short_hex().as_str()));
    let mut admin = admin::AdminState::load(&mut kv, &identity);

    // Bluetooth bring-up order matters: PIN and saved bonds are queued before the BLE session
    // starts, so the first session already has the right passkey and bond table.
    let mut last_bt_pin = parse_bt_pin(&loaded.bt_pin);
    wireless::send_cmd(wireless::WirelessCmd::SetBtPin { pin: last_bt_pin });
    let saved_bonds = storage::load_ble_bonds(&mut kv);
    ui.set_bt_bond_count(bond_count(&saved_bonds));
    wireless::send_cmd(wireless::WirelessCmd::LoadBonds { blob: saved_bonds });
    if last_bt_on {
        wireless::send_cmd(wireless::WirelessCmd::SetBtEnabled {
            enabled: true,
            companion_ble: last_bt_companion,
            device_name: loaded.node_name.clone(),
        });
    }

    // SX1262 LoRa radio on shared SPI2 (CS=GPIO9, BUSY=GPIO13, RST=GPIO17, DIO1=GPIO45,
    // 1.8 V TCXO on DIO3, US/Canada MeshCore default 910.525 MHz BW 62.5 kHz SF7 CR5).
    ui.set_boot_status(SharedString::from("Starting LoRa radio..."));
    slint::platform::update_timers_and_animations();
    window.draw_if_needed(|renderer| {
        frame_buffer.render_and_flush(renderer);
    });
    let lora_busy = Input::new(peripherals.GPIO13, esp_hal::gpio::InputConfig::default().with_pull(Pull::None));
    let lora_rst = Output::new(peripherals.GPIO17, Level::High, esp_hal::gpio::OutputConfig::default());
    let lora_dio1 = Input::new(peripherals.GPIO45, esp_hal::gpio::InputConfig::default().with_pull(Pull::Down));
    let mut active_radio_cfg = RadioConfig::from_settings(
        &loaded.freq_mhz,
        &loaded.bw_khz,
        &loaded.sf_val,
        &loaded.cr_val,
        &loaded.tx_dbm_str,
    );
    // Node info for the MeshCore app (identity, radio, battery not yet sampled, channels).
    send_companion_snapshot(
        ui.get_node_name().as_str(),
        &identity,
        &active_radio_cfg,
        0,
        companion_channels(&ChannelSecret::public(), &[]),
    );
    let mut radio = match Sx1262Radio::new(
        &shared_spi,
        lora_cs,
        lora_busy,
        lora_rst,
        lora_dio1,
        delay,
        active_radio_cfg,
    ) {
        Ok(mut r) => {
            match r.start_rx() {
                Ok(()) => println!(
                    "Metis Mesh OS: SX1262 ready @ {} Hz (SF{}, BW {} Hz, {} dBm) -> RX",
                    r.config().freq_hz,
                    r.config().sf,
                    r.config().bw_hz,
                    r.config().tx_dbm
                ),
                Err(e) => println!("Metis Mesh OS: SX1262 start_rx failed ({e:?})"),
            }
            // Settled either way so a failed radio cannot block the lock screen.
            boot_svc_mark(&ui, BOOT_SVC_LORA, "LoRa ready");
            Some(r)
        }
        Err(e) => {
            println!("Metis Mesh OS: SX1262 init failed ({e:?}), radio offline");
            boot_svc_mark(&ui, BOOT_SVC_LORA, "LoRa offline");
            None
        }
    };

    // Advertise button queue (Flood / Zero-Hop TX runs in the main loop where radio is owned).
    let pending_advert: Rc<RefCell<Option<alloc::string::String>>> = Rc::new(RefCell::new(None));
    {
        let pending_advert = pending_advert.clone();
        ui.on_send_advert(move |mode| {
            *pending_advert.borrow_mut() = Some(alloc::string::String::from(mode.as_str()));
        });
    }

    // Live #Public + user-joined channels state & callbacks.
    struct ExtraChannel {
        id: i32,
        name: alloc::string::String,
        secret: ChannelSecret,
        is_private: bool,
        messages: alloc::vec::Vec<MessageItem>,
        unread: i32,
    }

    let public_secret = ChannelSecret::public();
    const DEFAULT_VISIBLE_MESSAGES: usize = 24;
    let public_messages: Rc<RefCell<alloc::vec::Vec<MessageItem>>> =
        Rc::new(RefCell::new(alloc::vec::Vec::new()));
    let extra_channels: Rc<RefCell<alloc::vec::Vec<ExtraChannel>>> =
        Rc::new(RefCell::new(alloc::vec::Vec::new()));
    let next_channel_id: Rc<Cell<i32>> = Rc::new(Cell::new(1));
    let channels_dirty: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    {
        let restored = load_channels(&mut kv);
        if !restored.is_empty() {
            let mut chs = extra_channels.borrow_mut();
            let mut id = 1i32;
            for sc in restored {
                chs.push(ExtraChannel {
                    id,
                    name: sc.name,
                    secret: ChannelSecret(sc.secret),
                    is_private: sc.is_private,
                    messages: alloc::vec::Vec::new(),
                    unread: 0,
                });
                id += 1;
            }
            next_channel_id.set(id);
            println!("Metis Mesh OS: restored {} saved channel(s) from flash", chs.len());
        }
    }
    let public_visible_limit: Rc<Cell<usize>> = Rc::new(Cell::new(DEFAULT_VISIBLE_MESSAGES));
    let public_unread: Rc<Cell<i32>> = Rc::new(Cell::new(0));
    let mention_unread: Rc<Cell<i32>> = Rc::new(Cell::new(0));
    ui.set_unread_channels(0);
    ui.set_unread_dms(0);
    ui.set_unread_mentions(0);
    ui.set_packets_heard(0);
    ui.set_latest_rx_source(SharedString::new());
    ui.set_latest_rx_sender(SharedString::new());
    ui.set_latest_rx_body(SharedString::new());
    ui.set_latest_rx_count(0);
    ui.set_latest_rx_is_dm(false);
    let next_msg_id: Rc<Cell<i32>> = Rc::new(Cell::new(1));
    let pending_chat_tx: Rc<RefCell<Option<alloc::string::String>>> = Rc::new(RefCell::new(None));
    // Per-outgoing-message RX repeater echo log (shown when long-pressing a sent bubble).
    let heard_logs: Rc<RefCell<alloc::vec::Vec<(i32, alloc::vec::Vec<RxHeardEntry>)>>> =
        Rc::new(RefCell::new(alloc::vec::Vec::new()));
    let open_heard_msg_id: Rc<Cell<i32>> = Rc::new(Cell::new(-1));
    let blocked_senders: Rc<RefCell<alloc::vec::Vec<alloc::string::String>>> =
        Rc::new(RefCell::new(alloc::vec::Vec::new()));
    let pending_clear_history: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let pending_save_shared: Rc<
        RefCell<Option<(i32, alloc::string::String, alloc::string::String)>>,
    > = Rc::new(RefCell::new(None));

    // Seed #Public conversation so it is immediately ready to open and chat in.
    let rgb_color = |rgb: u32| -> Color {
        Color::from_rgb_u8(((rgb >> 16) & 0xFF) as u8, ((rgb >> 8) & 0xFF) as u8, (rgb & 0xFF) as u8)
    };
    let refresh_public_conv = {
        let extra_channels = extra_channels.clone();
        move |ui: &MetisMeshWindow, preview: &str, time: &str, unread: i32| {
            let mut items = alloc::vec::Vec::new();
            items.push(ConversationItem {
                id: 0,
                node_id: 0,
                title: SharedString::from("#Public"),
                avatar: SharedString::from(avatar_glyph("#Public").as_str()),
                accent: rgb_color(accent_rgb_for_name("#Public")),
                is_dm: false,
                is_private: false,
                // Hashtag channel: the key derives from the name, invites omit it.
                secret: SharedString::new(),
                region_scope: SharedString::from("Flood"),
                preview: SharedString::from(preview),
                time: SharedString::from(time),
                unread,
                has_mention: false,
            });
            let mut total_unread = unread;
            for ch in extra_channels.borrow().iter() {
                total_unread += ch.unread;
                let ch_preview = ch
                    .messages
                    .last()
                    .map(|m| format!("{}: {}", m.sender_name, m.body))
                    .unwrap_or_else(|| {
                        if ch.is_private {
                            alloc::string::String::from("Private AES-128 channel")
                        } else {
                            format!("MeshCore {} channel", ch.name)
                        }
                    });
                let ch_time = ch
                    .messages
                    .last()
                    .map(|m| m.timestamp.clone())
                    .unwrap_or_else(|| SharedString::from("now"));
                items.push(ConversationItem {
                    id: ch.id,
                    node_id: 0,
                    title: SharedString::from(ch.name.as_str()),
                    avatar: SharedString::from(avatar_glyph(&ch.name).as_str()),
                    accent: rgb_color(accent_rgb_for_name(&ch.name)),
                    is_dm: false,
                    is_private: ch.is_private,
                    // Only private channels carry a shareable key in their invites.
                    secret: if ch.is_private {
                        SharedString::from(ch.secret.to_hex().as_str())
                    } else {
                        SharedString::new()
                    },
                    region_scope: SharedString::from(if ch.is_private { "Private" } else { "Flood" }),
                    preview: SharedString::from(ch_preview.as_str()),
                    time: ch_time,
                    unread: ch.unread,
                    has_mention: false,
                });
            }
            ui.set_channels(ModelRc::new(VecModel::from(items)));
            ui.set_unread_channels(total_unread);
        }
    };
    refresh_public_conv(&ui, "MeshCore #Public channel — tap to chat", "now", 0);

    {
        let ui_weak = ui.as_weak();
        let public_messages = public_messages.clone();
        let extra_channels = extra_channels.clone();
        let public_visible_limit = public_visible_limit.clone();
        let public_unread = public_unread.clone();
        let mention_unread = mention_unread.clone();
        let refresh_public_conv = refresh_public_conv.clone();
        ui.on_open_conversation(move |conv_id| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_conv_mute_messages(csv_contains_id(
                    ui.get_muted_convs_csv().as_str(),
                    conv_id,
                ));
                ui.set_conv_mute_mentions(csv_contains_id(
                    ui.get_muted_mentions_csv().as_str(),
                    conv_id,
                ));
                if conv_id == 0 {
                    public_visible_limit.set(DEFAULT_VISIBLE_MESSAGES);
                    public_unread.set(0);
                    mention_unread.set(0);
                    ui.set_open_conversation_id(0);
                    ui.set_open_conversation_title(SharedString::from("#Public"));
                    ui.set_open_conversation_scope(SharedString::from("Flood"));
                    ui.set_open_conversation_secret(SharedString::from(public_secret.to_hex().as_str()));
                    let msgs = public_messages.borrow();
                    let preview = msgs
                        .last()
                        .map(|m| format!("{}: {}", m.sender_name, m.body))
                        .unwrap_or_else(|| alloc::string::String::from("MeshCore #Public channel"));
                    let last_time = msgs
                        .last()
                        .map(|m| m.timestamp.clone())
                        .unwrap_or_else(|| SharedString::from(""));
                    sync_public_messages_to_ui(&ui, &msgs, public_visible_limit.get());
                    refresh_public_conv(&ui, &preview, last_time.as_str(), 0);
                    ui.set_unread_mentions(0);
                    ui.set_latest_rx_source(SharedString::new());
                    ui.set_latest_rx_sender(SharedString::new());
                    ui.set_latest_rx_body(SharedString::new());
                    ui.set_latest_rx_count(0);
                } else {
                    let mut found = false;
                    {
                        let mut chs = extra_channels.borrow_mut();
                        if let Some(ch) = chs.iter_mut().find(|c| c.id == conv_id) {
                            ch.unread = 0;
                            ui.set_open_conversation_id(ch.id);
                            ui.set_open_conversation_title(SharedString::from(ch.name.as_str()));
                            ui.set_open_conversation_scope(SharedString::from(if ch.is_private {
                                "Private"
                            } else {
                                "Flood"
                            }));
                            ui.set_open_conversation_secret(SharedString::from(ch.secret.to_hex().as_str()));
                            sync_public_messages_to_ui(&ui, &ch.messages, DEFAULT_VISIBLE_MESSAGES);
                            found = true;
                        }
                    }
                    if found {
                        let msgs = public_messages.borrow();
                        let preview = msgs
                            .last()
                            .map(|m| format!("{}: {}", m.sender_name, m.body))
                            .unwrap_or_else(|| alloc::string::String::from("MeshCore #Public channel"));
                        let last_time = msgs
                            .last()
                            .map(|m| m.timestamp.clone())
                            .unwrap_or_else(|| SharedString::from(""));
                        refresh_public_conv(&ui, &preview, last_time.as_str(), public_unread.get());
                    }
                }
            }
        });
    }

    // Join / Create Channel from the `+` button in Channels inbox.
    {
        let ui_weak = ui.as_weak();
        let public_messages = public_messages.clone();
        let public_unread = public_unread.clone();
        let extra_channels = extra_channels.clone();
        let next_channel_id = next_channel_id.clone();
        let channels_dirty = channels_dirty.clone();
        let refresh_public_conv = refresh_public_conv.clone();
        ui.on_join_channel(move |raw_name, is_private, secret_hex| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let trimmed = raw_name.trim();
            if trimmed.is_empty() {
                show_toast(&ui, "error", "Channel Name", "Enter a channel name.");
                return;
            }
            // In Private mode, allow "Name:32hexkey" in the single input box.
            let (raw_title, inline_hex) = if is_private && secret_hex.trim().is_empty() {
                if let Some((n, k)) = trimmed.split_once(':') {
                    (n.trim(), k.trim())
                } else {
                    (trimmed, "")
                }
            } else {
                (trimmed, secret_hex.trim())
            };
            let name = if !is_private && !raw_title.starts_with('#') {
                format!("#{raw_title}")
            } else {
                alloc::string::String::from(raw_title)
            };
            if name.eq_ignore_ascii_case("#public") {
                ui.invoke_open_conversation(0);
                return;
            }
            if let Some(existing_id) = extra_channels
                .borrow()
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(&name))
                .map(|c| c.id)
            {
                show_toast(&ui, "info", "Channel", &format!("Already in {name}"));
                ui.invoke_open_conversation(existing_id);
                return;
            }
            let secret = if !is_private {
                ChannelSecret::from_hashtag(&name)
            } else if inline_hex.is_empty() {
                let seed = format!("{}:{}", name, Instant::now().as_ticks());
                ChannelSecret::from_hashtag(&seed)
            } else {
                match ChannelSecret::from_hex(inline_hex) {
                    Some(s) => s,
                    None => {
                        show_toast(&ui, "error", "Invalid Key", "Private key must be 32 hex chars.");
                        return;
                    }
                }
            };
            let id = next_channel_id.get();
            next_channel_id.set(id + 1);
            extra_channels.borrow_mut().push(ExtraChannel {
                id,
                name: name.clone(),
                secret,
                is_private,
                messages: alloc::vec::Vec::new(),
                unread: 0,
            });
            channels_dirty.set(true);
            let msgs = public_messages.borrow();
            let preview = msgs
                .last()
                .map(|m| format!("{}: {}", m.sender_name, m.body))
                .unwrap_or_else(|| alloc::string::String::from("MeshCore #Public channel"));
            let last_time = msgs
                .last()
                .map(|m| m.timestamp.clone())
                .unwrap_or_else(|| SharedString::from(""));
            refresh_public_conv(&ui, &preview, last_time.as_str(), public_unread.get());
            show_toast(
                &ui,
                "success",
                if is_private { "Private Channel" } else { "Channel Joined" },
                &name,
            );
            ui.invoke_open_conversation(id);
        });
    }
    // Unlock PIN setup/clear from Settings: the plaintext arrives once, is hashed
    // immediately, and only the hash is kept (bridged prop -> persisted Settings).
    {
        let ui_weak = ui.as_weak();
        ui.on_set_unlock_pin(move |pin| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pin = pin.trim();
            if pin.is_empty() {
                ui.set_unlock_pin_hash(SharedString::new());
                ui.set_unlock_pin_len(0);
                show_toast(&ui, "info", "Unlock PIN", "PIN cleared.");
                return;
            }
            if !metis_mesh_core::settings::is_valid_unlock_pin(pin) {
                show_toast(&ui, "error", "Invalid PIN", "PIN must be 4–8 characters (letters, numbers or symbols).");
                ui.set_pin_lock_enabled(false);
                return;
            }
            ui.set_unlock_pin_hash(SharedString::from(
                metis_mesh_core::settings::unlock_pin_hash(pin).as_str(),
            ));
            ui.set_unlock_pin_len(pin.chars().count() as i32);
            show_toast(&ui, "success", "Unlock PIN", "PIN saved — required to unlock.");
        });
    }
    {
        let ui_weak = ui.as_weak();
        let public_messages = public_messages.clone();
        let public_visible_limit = public_visible_limit.clone();
        ui.on_load_older_messages(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_open_conversation_id() == 0 {
                    let next_lim = public_visible_limit.get().saturating_add(20).min(64);
                    public_visible_limit.set(next_lim);
                    sync_public_messages_to_ui(&ui, &public_messages.borrow(), next_lim);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_toggle_conv_mute(move |conv_id, muted| {
            if let Some(ui) = ui_weak.upgrade() {
                let updated = csv_set_id(ui.get_muted_convs_csv().as_str(), conv_id, muted);
                ui.set_muted_convs_csv(SharedString::from(updated.as_str()));
                ui.set_conv_mute_messages(muted);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_toggle_conv_mute_mentions(move |conv_id, muted| {
            if let Some(ui) = ui_weak.upgrade() {
                let updated = csv_set_id(ui.get_muted_mentions_csv().as_str(), conv_id, muted);
                ui.set_muted_mentions_csv(SharedString::from(updated.as_str()));
                ui.set_conv_mute_mentions(muted);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_close_conversation(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_open_conversation_id(-1);
            }
        });
    }
    let emoji_registry: Rc<RefCell<EmojiRegistry>> =
        Rc::new(RefCell::new(EmojiRegistry::from_ui(&ui)));
    // Load cached emoji.pack from internal flash into PSRAM at boot (no SD card required).
    if let Some(raw) = load_emoji_pack_flash(&mut kv) {
        match metis_mesh_core::emoji_pack::EmojiPack::from_bytes(raw) {
            Ok(pack) => {
                println!(
                    "Metis Mesh OS: loaded emoji.pack from internal flash ({} glyphs, {}px, {} KB in PSRAM)",
                    pack.glyph_count(),
                    pack.px(),
                    pack.byte_len() / 1024
                );
                emoji_registry.borrow_mut().set_pack(pack);
                ui.set_emoji_pack_loaded(true);
                ui.set_emoji_picker_cat(0);
                let entries = emoji_registry.borrow().picker_entries(0);
                ui.set_emoji_picker_items(ModelRc::new(VecModel::from(entries)));
            }
            Err(e) => println!("Metis Mesh OS: cached internal emoji.pack invalid ({:?})", e),
        }
    }
    {
        let ui_weak = ui.as_weak();
        let emoji_registry = emoji_registry.clone();
        ui.on_composer_text_changed(move |text| {
            if let Some(ui) = ui_weak.upgrade() {
                let runs = emoji_registry.borrow().to_composer_runs(text.as_str());
                ui.set_composer_runs(ModelRc::new(VecModel::from(runs)));
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let emoji_registry = emoji_registry.clone();
        ui.on_select_emoji_category(move |cat| {
            if let Some(ui) = ui_weak.upgrade() {
                let entries = emoji_registry.borrow().picker_entries(cat);
                ui.set_emoji_picker_items(ModelRc::new(VecModel::from(entries)));
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let pending_chat_tx = pending_chat_tx.clone();
        ui.on_send_message(move |text| {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                *pending_chat_tx.borrow_mut() = Some(alloc::string::String::from(trimmed));
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_composer_runs(ModelRc::new(VecModel::from(alloc::vec::Vec::new())));
            }
        });
    }
    // Sent-bubble long-press: populate RX Heard Log overlay for `msg_id`.
    {
        let ui_weak = ui.as_weak();
        let heard_logs = heard_logs.clone();
        let open_heard_msg_id = open_heard_msg_id.clone();
        ui.on_load_heard_log(move |msg_id| {
            open_heard_msg_id.set(msg_id);
            if let Some(ui) = ui_weak.upgrade() {
                let entries = heard_logs
                    .borrow()
                    .iter()
                    .find(|(id, _)| *id == msg_id)
                    .map(|(_, list)| list.clone())
                    .unwrap_or_default();
                ui.set_rx_heard_log(ModelRc::new(VecModel::from(entries)));
            }
        });
    }
    // Message long-press actions: Copy, ACK, Block, Delete.
    {
        let ui_weak = ui.as_weak();
        let public_messages = public_messages.clone();
        let blocked_senders = blocked_senders.clone();
        ui.on_message_action(move |msg_id, action| {
            let Some(ui) = ui_weak.upgrade() else { return };
            match action.as_str() {
                "delete" => {
                    let mut msgs = public_messages.borrow_mut();
                    msgs.retain(|m| m.id != msg_id);
                    if ui.get_open_conversation_id() == 0 {
                        ui.set_messages(ModelRc::new(VecModel::from(msgs.clone())));
                    }
                    show_toast(&ui, "info", "Message Deleted", "Removed from thread");
                }
                "copy" => {
                    let preview = public_messages
                        .borrow()
                        .iter()
                        .find(|m| m.id == msg_id)
                        .map(|m| alloc::string::String::from(m.body.as_str()))
                        .unwrap_or_default();
                    show_toast(&ui, "info", "Copied", &preview);
                }
                "ack" => {
                    let mut msgs = public_messages.borrow_mut();
                    if let Some(m) = msgs.iter_mut().find(|m| m.id == msg_id) {
                        m.status = SharedString::from("ACKed");
                    }
                    if ui.get_open_conversation_id() == 0 {
                        ui.set_messages(ModelRc::new(VecModel::from(msgs.clone())));
                    }
                    show_toast(&ui, "success", "Marked ACK", "Message acknowledged");
                }
                "block" => {
                    let mut msgs = public_messages.borrow_mut();
                    let sender = msgs
                        .iter()
                        .find(|m| m.id == msg_id)
                        .map(|m| alloc::string::String::from(m.sender_name.as_str()));
                    if let Some(name) = sender {
                        let mut blocked = blocked_senders.borrow_mut();
                        if !blocked.iter().any(|s| s == &name) {
                            blocked.push(name.clone());
                        }
                        msgs.retain(|m| m.sender_name.as_str() != name.as_str());
                        if ui.get_open_conversation_id() == 0 {
                            ui.set_messages(ModelRc::new(VecModel::from(msgs.clone())));
                        }
                        show_toast(&ui, "warn", "Sender Blocked", &name);
                    }
                }
                _ => {}
            }
        });
    }
    // Channel / DM Settings overlay actions: mark_read, delete_history, reset_path.
    {
        let ui_weak = ui.as_weak();
        let public_unread = public_unread.clone();
        let pending_clear_history = pending_clear_history.clone();
        ui.on_conv_action(move |conv_id, action| {
            let Some(ui) = ui_weak.upgrade() else { return };
            match action.as_str() {
                "mark_read" => {
                    if conv_id == 0 {
                        public_unread.set(0);
                        ui.set_unread_channels(0);
                    }
                }
                "delete_history" => {
                    if conv_id == 0 {
                        pending_clear_history.set(true);
                    }
                }
                "reset_path" => {
                    show_toast(&ui, "info", "Path Reset", "Will auto-discover on next TX");
                }
                _ => {}
            }
        });
    }
    // Swipe-delete or "Remove Channel": clears #Public history, or removes user-joined channels.
    {
        let ui_weak = ui.as_weak();
        let pending_clear_history = pending_clear_history.clone();
        let extra_channels = extra_channels.clone();
        let channels_dirty = channels_dirty.clone();
        let public_messages = public_messages.clone();
        let public_unread = public_unread.clone();
        let refresh_public_conv = refresh_public_conv.clone();
        ui.on_delete_conversation(move |conv_id| {
            if conv_id == 0 {
                pending_clear_history.set(true);
            } else {
                extra_channels.borrow_mut().retain(|c| c.id != conv_id);
                channels_dirty.set(true);
                if let Some(ui) = ui_weak.upgrade() {
                    if ui.get_open_conversation_id() == conv_id {
                        ui.set_open_conversation_id(-1);
                    }
                    let msgs = public_messages.borrow();
                    let preview = msgs
                        .last()
                        .map(|m| format!("{}: {}", m.sender_name, m.body))
                        .unwrap_or_else(|| alloc::string::String::from("MeshCore #Public channel"));
                    let last_time = msgs
                        .last()
                        .map(|m| m.timestamp.clone())
                        .unwrap_or_else(|| SharedString::from(""));
                    refresh_public_conv(&ui, &preview, last_time.as_str(), public_unread.get());
                }
            }
        });
    }
    // Inline shared contact chip (`[ + Add <Name> ]`).
    {
        let pending_save_shared = pending_save_shared.clone();
        ui.on_save_shared_contact(move |msg_id, name, key| {
            let name = name.trim();
            let key = key.trim();
            if !name.is_empty() || !key.is_empty() {
                *pending_save_shared.borrow_mut() = Some((
                    msg_id,
                    alloc::string::String::from(name),
                    alloc::string::String::from(key),
                ));
            }
        });
    }
    // Maps app intent flags (handlers live in `pump_map` in the main loop).
    let pending_map_download: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let pending_map_refresh: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let pending_map_filter: Rc<RefCell<alloc::string::String>> =
        Rc::new(RefCell::new(alloc::string::String::new()));
    let pending_map_focus: Rc<RefCell<Option<(f64, f64)>>> = Rc::new(RefCell::new(None));
    let pending_map_pan: Rc<RefCell<(f32, f32)>> = Rc::new(RefCell::new((0.0, 0.0)));
    wire_map_callbacks(
        &ui,
        &pending_map_download,
        &pending_map_refresh,
        &pending_map_filter,
        &pending_map_pan,
    );

    // Inline GPS coordinate chip (`[ 📍 lat, lon ]`) -> jump to Map view.
    {
        let ui_weak = ui.as_weak();
        let pending_map_focus = pending_map_focus.clone();
        ui.on_open_gps_pin(move |lat, lon, label| {
            *pending_map_focus.borrow_mut() = Some((f64::from(lat), f64::from(lon)));
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_map_auto_follow(false);
                ui.set_active_app(SharedString::from("map"));
                let lat_e3 = (lat * 1000.0) as i32;
                let lon_e3 = (lon * 1000.0) as i32;
                show_toast(
                    &ui,
                    "info",
                    if label.is_empty() { "Map Pin" } else { label.as_str() },
                    &format!(
                        "{}.{:03}, {}.{:03}",
                        lat_e3 / 1000,
                        (lat_e3 % 1000).abs(),
                        lon_e3 / 1000,
                        (lon_e3 % 1000).abs()
                    ),
                );
            }
        });
    }

    let mut rx_buf = alloc::vec![0u8; MAX_PACKET_LEN].into_boxed_slice();
    let mut dedup: DedupCache<64> = DedupCache::new();
    // Maps outgoing channel packet dedup_hash -> (MessageItem.id, conv_id) so repeated copies increment heard_count.
    let mut recent_tx_hashes: alloc::vec::Vec<([u8; 8], i32, i32)> = alloc::vec::Vec::new();
    // Wall clock with WADAMESH-style source hierarchy:
    //   0 = Floor (cold-boot restored message) / single unconfirmed peer
    //   1 = PeerConsensus (2+ distinct peers agreeing within +/-5 min)
    //   2 = GpsUtc (authoritative GNSS time — always wins)
    let mut wall_clock: Option<(u32, Instant, u8)> = None;
    let mut peer_clock_votes: alloc::vec::Vec<([u8; 32], u32, Instant)> = alloc::vec::Vec::new();
    let boot_tz_str = ui.get_timezone();
    println!(
        "Metis Mesh OS: clock tz='{}' (offset={}s)",
        boot_tz_str.as_str(),
        parse_tz_offset_secs(boot_tz_str.as_str())
    );
    if let Some(rtc_unix) = rtc_load_wall_clock(&rtc) {
        wall_clock = Some((rtc_unix, Instant::now(), 1));
        apply_clock_to_ui(&ui, rtc_unix);
        println!("Metis Mesh OS: clock preloaded from ESP32-S3 RTC ({})", rtc_unix);
    } else {
        ui.set_time_str(SharedString::from("--:--"));
        ui.set_ampm_str(SharedString::new());
    }
    let mut last_clock_ui_update = Instant::now();
    let mut heard_nodes: alloc::vec::Vec<([u8; 32], NodeRole)> = alloc::vec::Vec::new();
    // Each entry tracks (stored_contact, ui_item, last_flash_persist_time).
    let mut heard_contacts: alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)> =
        alloc::vec::Vec::new();

    // Persistent message & contact stores on internal `storage` flash + optional microSD mirror.
    let mut msg_store = MessageStore::new();
    let mut contact_store = ContactStore::new();
    let mut sd_msg_archive = history::SdAppendCursor::messages();
    let mut sd_contact_archive = history::SdAppendCursor::contacts();

    // Restore persisted #Public chat messages from internal flash at boot.
    {
        let boot_tz = parse_tz_offset_secs(ui.get_timezone().as_str());
        let boot_24h = ui.get_use_24h();
        let restored = msg_store.load(&mut kv, 64);
        let mut max_id: u32 = 0;
        let mut max_ts: u32 = 0;
        let mut last_preview: Option<(
            alloc::string::String,
            alloc::string::String,
            alloc::string::String,
            alloc::string::String,
        )> = None;
        {
            let mut msgs = public_messages.borrow_mut();
            for m in &restored {
                if m.id > max_id {
                    max_id = m.id;
                }
                if m.timestamp_s >= 1_700_000_000 && m.timestamp_s > max_ts {
                    max_ts = m.timestamp_s;
                }
                if m.conversation_id == 0 {
                    let local_name = ui.get_node_name();
                    let mut item = stored_message_to_item(m, &emoji_registry.borrow(), local_name.as_str());
                    let display_t = if m.timestamp_s >= 1_700_000_000 {
                        let t = format_time_hm(m.timestamp_s, boot_tz, boot_24h);
                        item.timestamp = SharedString::from(t.as_str());
                        t
                    } else if m.time_label.is_empty() {
                        alloc::string::String::from("saved")
                    } else {
                        m.time_label.clone()
                    };
                    msgs.push(item);
                    last_preview = Some((
                        format!("{}: {}", m.sender_name, m.body),
                        display_t,
                        m.sender_name.clone(),
                        m.body.clone(),
                    ));
                }
            }
        }
        if max_id > 0 {
            next_msg_id.set((max_id as i32).saturating_add(1).max(1));
        }
        if let Some((preview, time_lbl, _sender, _body)) = last_preview {
            refresh_public_conv(&ui, &preview, time_lbl.as_str(), 0);
        }
        // Cold-boot fallback: if RTC RAM was cleared (full power-off), seed the clock from
        // the newest persisted message timestamp so the Lock Screen shows time immediately
        // until GPS UTC or a newer mesh packet arrives.
        if wall_clock.is_none() && max_ts >= 1_700_000_000 {
            wall_clock = Some((max_ts, Instant::now(), 0));
            apply_clock_to_ui(&ui, max_ts);
        }
    }

    // Contacts filter, sort, search & pagination state (16 rows/page to keep Slint fast).
    let mut contacts_filter: i32 = 0;
    let mut contacts_sort: i32 = 0;
    let mut contacts_search = alloc::string::String::new();
    let mut contacts_page: usize = 0;
    let pending_contacts_filter: Rc<RefCell<Option<(i32, i32, alloc::string::String)>>> =
        Rc::new(RefCell::new(None));
    let pending_contacts_page_delta: Rc<Cell<i32>> = Rc::new(Cell::new(0));
    {
        let pending_contacts_filter = pending_contacts_filter.clone();
        ui.on_filter_contacts(move |filt, sort, q| {
            *pending_contacts_filter.borrow_mut() =
                Some((filt, sort, alloc::string::String::from(q.as_str())));
        });
    }
    {
        let pending_contacts_page_delta = pending_contacts_page_delta.clone();
        ui.on_contacts_prev_page(move || {
            pending_contacts_page_delta.set(-1);
        });
    }
    {
        let pending_contacts_page_delta = pending_contacts_page_delta.clone();
        ui.on_contacts_next_page(move || {
            pending_contacts_page_delta.set(1);
        });
    }

    // Active Discover app (empty until Scan Now; populated by live NODE_DISCOVER_RESP / zero-hop Advert).
    let mut discover_repeaters_only: bool = true;
    let mut discover_was_open: bool = false;
    let mut discover_scanning: bool = false;
    let mut discover_reprobed: bool = false;
    let mut discover_countdown: i32 = 0;
    let mut discover_scan_tag: u32 = 0;
    let mut discover_results: alloc::vec::Vec<DiscoverEntry> = alloc::vec::Vec::new();
    let mut last_discover_tick = Instant::now();
    let mut last_discover_probe: Option<Instant> = None;
    let pending_discover_scan: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let pending_discover_add: Rc<Cell<Option<i32>>> = Rc::new(Cell::new(None));
    let pending_discover_fav: Rc<Cell<Option<i32>>> = Rc::new(Cell::new(None));
    let pending_discover_filter: Rc<Cell<Option<bool>>> = Rc::new(Cell::new(None));
    {
        let pending_discover_scan = pending_discover_scan.clone();
        ui.on_discover_scan_now(move || {
            pending_discover_scan.set(true);
        });
    }
    {
        let pending_discover_add = pending_discover_add.clone();
        ui.on_discover_add_contact(move |node_id| {
            pending_discover_add.set(Some(node_id));
        });
    }
    {
        let pending_discover_fav = pending_discover_fav.clone();
        ui.on_discover_toggle_favorite(move |node_id| {
            pending_discover_fav.set(Some(node_id));
        });
    }
    {
        let pending_discover_filter = pending_discover_filter.clone();
        ui.on_discover_filter_changed(move |ro| {
            pending_discover_filter.set(Some(ro));
        });
    }

    // Signal & Traffic probe intent, raised by the `SIGNAL.MAP` app through
    // HostTelemetry (auto-probe uses the Settings-backed signal-auto-discover
    // / signal-poll-interval root properties directly).
    let pending_signal_probe: Rc<Cell<bool>> = Rc::new(Cell::new(false));

    // Restore persisted contacts/nodes from internal flash at boot.
    {
        let restored = contact_store.load(&mut kv, 128);
        for c in restored {
            let role = contact_role_to_node_role(c.role);
            heard_nodes.push((c.public_key, role));
            let item = stored_contact_to_item(&c);
            heard_contacts.push((c, item, Some(Instant::now())));
        }
        // Claim table is source of truth: re-stamp claimed bits on any restored match,
        // then always push Admin rows (even when the contact fell out of the 128 window).
        let stamped = admin::reconcile_claimed_bits(&mut heard_contacts, &admin.claims);
        if stamped > 0 {
            // Persist only contacts that were just upgraded / re-flagged.
            for e in admin.claims.iter() {
                if let Some((c, _, _)) = heard_contacts.iter().find(|(c, _, _)| {
                    c.claimed && (c.public_key == e.pubkey || c.public_key[..8] == e.pubkey[..8])
                }) {
                    let _ = contact_store.upsert(&mut kv, c);
                }
            }
            println!("admin: re-stamped claimed on {stamped} contact(s)");
        }
        // Claimed nodes must always be visible in Contacts/Admin even when their
        // contact record fell out of the 128-row restore window: synthesize a
        // placeholder row (the real name replaces it on the next Device Refresh).
        for e in admin.claims.iter() {
            let known = heard_contacts.iter().any(|(c, _, _)| {
                !c.deleted && (c.public_key == e.pubkey || c.public_key[..8] == e.pubkey[..8])
            });
            if known {
                continue;
            }
            if heard_contacts.len() >= 128 && !evict_stalest_disposable(&mut heard_contacts) {
                println!(
                    "admin: no room to materialize claimed contact {:02x}{:02x}…",
                    e.pubkey[0], e.pubkey[1]
                );
                continue;
            }
            let c = StoredContact {
                public_key: e.pubkey,
                name: format!(
                    "Node-{:02X}{:02X}{:02X}{:02X}",
                    e.pubkey[0], e.pubkey[1], e.pubkey[2], e.pubkey[3]
                ),
                role: node_role_to_u8(NodeRole::Repeater),
                favorite: false,
                saved: true,
                claimed: true,
                deleted: false,
                rssi_dbm: 0,
                snr_x10: 0,
                hops: 0,
                last_seen_ts: 0,
                location_e6: None,
            };
            if heard_nodes.len() < 128 {
                heard_nodes.push((c.public_key, NodeRole::Repeater));
            }
            let item = stored_contact_to_item(&c);
            heard_contacts.push((c.clone(), item, Some(Instant::now())));
            // RAM only — never persist the placeholder. The contact ring is
            // latest-wins per key, so a stored `Node-XXXX` record would
            // shadow the real learned name on every later boot (this is why
            // a claimed repeater's name reverted after flashing/rebooting).
            println!(
                "admin: materialized claimed contact {:02x}{:02x}{:02x}{:02x}… into Contacts (placeholder, not persisted)",
                e.pubkey[0], e.pubkey[1], e.pubkey[2], e.pubkey[3]
            );
        }
        if !heard_contacts.is_empty() {
            let repeaters = heard_nodes
                .iter()
                .filter(|(_, role)| *role == NodeRole::Repeater)
                .count() as i32;
            ui.set_nodes_heard(heard_nodes.len() as i32);
            ui.set_repeaters_heard(repeaters);
            sync_contacts_to_ui(
                &ui,
                &heard_contacts,
                contacts_filter,
                contacts_sort,
                &contacts_search,
                &mut contacts_page,
            );
        }
        admin::sync_claimed_list(&ui, &heard_contacts, &admin.claims);
    }

    // Device Info overlay + Admin app callbacks only record intent; the loop below acts on it.
    let pending_info_open: Rc<Cell<Option<i32>>> = Rc::new(Cell::new(None));
    let pending_info_action: Rc<Cell<Option<InfoAction>>> = Rc::new(Cell::new(None));
    let mut device_info_node: Option<i32> = None;
    let mut claims_dirty = false;
    let mut admin_was_open = false;
    // Claim tapped before the node's advert (full key) was heard; the advert
    // handler opens the password prompt as soon as the full key arrives.
    let mut pending_claim_prefix: Option<[u8; 8]> = None;
    let admin_events: Rc<admin::AdminEvents> = Rc::new(admin::AdminEvents::default());
    wire_info_admin_callbacks(&ui, &pending_info_open, &pending_info_action, &admin_events);

    // Terminal: callbacks only raise intent flags; `handle_terminal` (inside
    // the admin pump) runs local commands or logs in to a claimed repeater
    // with the saved admin password and runs the raw CLI there.
    let terminal_events: Rc<TerminalEvents> = Rc::new(TerminalEvents::default());
    let mut terminal_state = TerminalState::default();
    {
        let e = terminal_events.clone();
        ui.on_terminal_select_target(move |id| e.select.set(Some(id)));
        let e = terminal_events.clone();
        ui.on_terminal_run_cmd(move |cmd| {
            *e.run.borrow_mut() = Some(alloc::string::String::from(cmd.as_str()));
        });
        let e = terminal_events.clone();
        ui.on_terminal_clear(move || e.clear.set(true));
    }
    term_push(&mut terminal_state, &ui, "Metis Mesh OS Terminal");
    term_push(
        &mut terminal_state,
        &ui,
        "Targets: this T-Deck or a claimed device. Type 'help'.",
    );

    // Contact Exchange (BLE card swap): the screen is the seeded `XFER.MAP`
    // app; its taps arrive as host intents drained into `transfer_events`
    // (see the `.mapp` host block), and the main loop's `pump_transfer` owns
    // BLE commands, timeouts and saves.
    let transfer_events: Rc<TransferEvents> = Rc::new(TransferEvents::default());
    let mut transfer_state = TransferState::default();

    // Persistent contact management callbacks (Delete / Add).
    let pending_delete_contact: Rc<Cell<Option<i32>>> = Rc::new(Cell::new(None));
    let pending_add_contact: Rc<RefCell<Option<(alloc::string::String, alloc::string::String)>>> =
        Rc::new(RefCell::new(None));
    {
        let pending_delete_contact = pending_delete_contact.clone();
        ui.on_delete_contact(move |node_id| {
            pending_delete_contact.set(Some(node_id));
        });
    }
    {
        let pending_add_contact = pending_add_contact.clone();
        ui.on_add_contact(move |name, key| {
            let n = name.trim();
            let k = key.trim();
            if !n.is_empty() || !k.is_empty() {
                *pending_add_contact.borrow_mut() = Some((
                    alloc::string::String::from(n),
                    alloc::string::String::from(k),
                ));
            }
        });
    }

    let mut packets_heard_total: i32 = 0;
    // 48 half-hour buckets for today's packets-heard lock-screen graph.
    let mut pkt_slots: [u32; 48] = [0; 48];
    let mut pkt_day_num: Option<i64> = None;
    let mut last_pkt_use_24h: bool = ui.get_use_24h();
    let mut smoothed_rssi_dbm: Option<i16> = None;
    let mut smoothed_snr_x10: Option<i16> = None;
    let mut tx_flood_total: i32 = 0;
    let mut tx_direct_total: i32 = 0;
    let mut rx_flood_total: i32 = 0;
    let mut rx_direct_total: i32 = 0;
    // Airtime app: real session TX/RX airtime accounting (see radio.rs).
    let mut airtime = radio::AirtimeTracker::new();
    let mut last_air_tick = Instant::now();
    // Signal app auto-probe: last Discover-probe sent for live RF refresh.
    let mut last_signal_probe = Instant::now();
    // Maps app: availability gate, SD tile store, viewport composition.
    let mut map_state = maps::MapState::new();

    // T-Deck Plus GNSS receiver on UART1 (GPIO43 TX, GPIO44 RX, auto-baud 38400 -> 9600).
    if let Ok(gnss_uart) = Uart::new(
        peripherals.UART1,
        UartConfig::default().with_baudrate(38_400),
    ) {
        let gnss_uart = gnss_uart
            .with_tx(peripherals.GPIO43)
            .with_rx(peripherals.GPIO44)
            .into_async();
        spawn_logged(&spawner, gps::gps_task(gnss_uart), "GNSS");
        println!("Metis Mesh OS: GNSS UART1 started (GPIO43/44 @ 38400 baud, 9600 fallback)");
        boot_svc_mark(&ui, BOOT_SVC_GNSS, "GNSS started");
    } else {
        println!("Metis Mesh OS: GNSS UART1 init failed");
        boot_svc_mark(&ui, BOOT_SVC_GNSS, "GNSS offline");
    }

    // GPS auto-detect preset state (runs once on first valid fix if !lora_preset_locked,
    // or on demand when the user taps "Auto-Detect via GPS").
    let gps_detect_requested = Rc::new(Cell::new(false));
    {
        let gps_detect_requested = gps_detect_requested.clone();
        let ui_weak = ui.as_weak();
        ui.on_gps_detect_preset(move || {
            gps_detect_requested.set(true);
            if let Some(ui) = ui_weak.upgrade() {
                show_toast(&ui, "info", "GPS Auto-Detect", "Checking satellite fix...");
            }
        });
    }
    let mut latest_gps_fix: Option<GpsFix> = None;
    let mut latest_skyplot: Option<metis_mesh_core::gps::GpsSkyplot> = None;
    // Swept-spectrum engine (Spectrum `.mapp`): while that app is open and
    // scanning, the loop borrows the SX1262 from the mesh, sweeps 96 bins a
    // few at a time, and restores the mesh config when the scan stops.
    let mut spec_state = metis_mesh_core::spectrum::SpectrumState::new();
    let mut spec_open = false;
    let mut spec_scanning = false;
    let mut spec_width: u8 = metis_mesh_core::spectrum::WIDTH_FULL;
    let mut spec_view: u8 = metis_mesh_core::spectrum::VIEW_CHANNEL;
    let mut spec_center_hz: u32 = 915_000_000;
    let mut spec_pos: usize = 0;
    let mut spec_err_logged = false;
    let mut last_mapp_tick = Instant::now();
    let mut market_was_open = false;
    let mut market_wifi_was_up = ui.get_wifi_status().as_str().starts_with("Connected:");
    let mut market_banner_until: Option<Instant> = None;
    let mut wifi_connected_toast_sent = false;

    // Firmware install: the Settings button only raises a flag. The job itself runs in the
    // main loop, where the SD card and flash are owned.
    let install_requested = Rc::new(Cell::new(false));
    {
        let install_requested = install_requested.clone();
        ui.on_install_firmware(move || install_requested.set(true));
    }
    let mut installer_job: Option<Install> = None;
    let mut confirm_retry_at_ms: u64 = 0;
    // Tracks `save_to_sd` so turning it on live catches the SD archives up.
    let mut sd_archive_enabled = false;
    let mut last_history_write = Instant::now();

    let mut last_bat_poll = Instant::now();
    let mut charge_anchor: Option<(u8, Instant)> = None;
    let mut discharge_ratchet = metis_mesh_core::battery::DischargeRatchet::new();
    let mut last_cal_full_mv = battery_full_mv(&ui);
    // When the charging state last changed (boot counts as a change, so calibration waits).
    let mut last_charge_edge = Instant::now();
    let mut battery_samples: alloc::vec::Vec<metis_mesh_core::battery::BatterySample> =
        match history::load_from(&mut flash_fs) {
            Ok(samples) => {
                let keep_from = samples.len().saturating_sub(144);
                samples[keep_from..].to_vec()
            }
            Err(e) => {
                println!("Metis Mesh OS: battery history load failed ({:?})", e);
                alloc::vec::Vec::new()
            }
        };
    if let Some(adc_mv) = read_battery_adc_mv(&mut adc1, &mut bat_pin) {
        let (bat_mv, pct) = battery.update(adc_mv, last_cal_full_mv);
        // Detector uses the raw reading: the EMA would blunt the fast plug/unplug step.
        let charging = charge_detector.update(adc_mv.saturating_mul(2));
        let shown_pct = discharge_ratchet.update(pct, charging);
        ui.set_battery_charging(charging);
        ui.set_battery_raw_pct(shown_pct as i32);
        ui.set_battery_v(SharedString::from(format!(
            "{}.{:02} V",
            bat_mv / 1000,
            (bat_mv % 1000) / 10
        )));
        publish_calibration(&ui, bat_mv, charging, 0);
        battery_samples.push(metis_mesh_core::battery::BatterySample {
            pct: ui.get_battery_pct().clamp(0, 100) as u8,
            charging,
            awake: true,
            screen_on: true,
        });
        let summary = history::summarize(&battery_samples);
        ui.set_battery_has_data(!summary.graph.is_empty());
        ui.set_battery_graph_img(metis_mesh_ui::graph_img::render_polyline_image(
            &summary.graph,
            244,
            72,
            metis_mesh_ui::graph_img::ACCENT_CYAN,
            32,
        ));
        ui.set_battery_awake_cycles(summary.stats.awake_cycles as i32);
        ui.set_battery_screen_on_pct(i32::from(summary.stats.screen_on_pct));
        ui.set_battery_sleep_pct(i32::from(summary.stats.sleep_pct));
        println!(
            "Metis Mesh OS: battery initial = {}.{:02} V ({}% shown, cal_full={} mV, chg={}, adc={} mV)",
            bat_mv / 1000,
            (bat_mv % 1000) / 10,
            pct,
            battery_full_mv(&ui),
            charging,
            adc_mv
        );
    }
    let mut steps_total: u32 = 0;
    let mut clicks_total: u32 = 0;
    let mut last_tb_report = Instant::now();
    let mut screen_timeout = ScreenTimeout::new(Instant::now().as_millis());

    // First microSD poll so the boot rail does not wait on the 3 s heartbeat.
    // A missing card still counts as settled (Files will show “not inserted”).
    ui.set_boot_status(SharedString::from("Checking microSD..."));
    if let Some(service) = sd.as_mut() {
        match service.poll() {
            sd::SdEvent::Mounted => {
                println!(
                    "Metis Mesh OS: microSD mounted ({} MB)",
                    service.capacity_bytes() / (1024 * 1024)
                );
                ui.set_sd_card_mounted(true);
                ui.set_sd_needs_format(false);
                publish_sd_usage(&ui, Some(service));
            }
            sd::SdEvent::Unreadable => {
                ui.set_sd_card_mounted(false);
                ui.set_sd_needs_format(true);
            }
            sd::SdEvent::Removed | sd::SdEvent::NoChange => {
                ui.set_sd_card_mounted(false);
            }
        }
    }
    boot_svc_mark(&ui, BOOT_SVC_SD, "Storage ready");
    let mut last_sd_poll = Instant::now();

    if INPUT_BRINGUP_DONE.load(core::sync::atomic::Ordering::Acquire) {
        boot_svc_mark(&ui, BOOT_SVC_INPUT, "Input ready");
    } else {
        ui.set_boot_status(SharedString::from("Probing input..."));
    }

    println!("Metis Mesh OS: Slint UI mounted, entering render loop");

    loop {
        let now_ms = Instant::now().as_millis();

        // Boot rail: OR in input once GT911 or Q10 (or both failed) settles.
        if (ui.get_boot_svc_mask() & BOOT_SVC_INPUT) == 0
            && INPUT_BRINGUP_DONE.load(core::sync::atomic::Ordering::Acquire)
        {
            boot_svc_mark(&ui, BOOT_SVC_INPUT, "Input ready");
        }
        if ui.get_boot_svc_mask() == (BOOT_SVC_STORAGE
            | BOOT_SVC_INPUT
            | BOOT_SVC_SD
            | BOOT_SVC_LORA
            | BOOT_SVC_GNSS)
            && ui.get_boot_status().as_str() != "Ready"
        {
            ui.set_boot_status(SharedString::from("Ready"));
        }

        // Drain GT911 touch events into the Slint window, coalescing consecutive
        // `Move` frames so slow software-rendered views (e.g. Flickable) never jump
        // from a burst of stale moves, while always preserving `Down`/`Up` in order.
        let mut pending_move: Option<TouchEvent> = None;
        while let Ok(event) = TOUCH_EVENTS.try_receive() {
            if screen_timeout.record_activity(now_ms) {
                backlight
                    .borrow_mut()
                    .set_level(saved_brightness.get().max(1), &delay);
                ui.set_screen_asleep(false);
                println!("Metis Mesh OS: wake from screen timeout (touch)");
                pending_move = None;
                continue;
            }
            match event {
                TouchEvent::Move(_, _) => {
                    pending_move = Some(event);
                }
                TouchEvent::Down(_, _) => {
                    if let Some(mv) = pending_move.take() {
                        dispatch_touch(&window, mv);
                    }
                    focus.clear_focus();
                    dispatch_touch(&window, event);
                }
                TouchEvent::Up(_, _) => {
                    if let Some(mv) = pending_move.take() {
                        dispatch_touch(&window, mv);
                    }
                    dispatch_touch(&window, event);
                }
            }
        }
        if let Some(mv) = pending_move {
            dispatch_touch(&window, mv);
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

        // Poll GPIO4 Battery ADC every 5 seconds (8-sample trimmed mean, eFuse-calibrated mV),
        // skipping reads for 3 s after any LoRa TX so +22 dBm current sag doesn't bias the reading.
        let tx_settled = radio
            .as_ref()
            .map_or(true, |r| r.tx_settled(Duration::from_secs(3)));
        if last_bat_poll.elapsed() >= Duration::from_secs(5) && tx_settled {
            last_bat_poll = Instant::now();
            if let Some(adc_mv) = read_battery_adc_mv(&mut adc1, &mut bat_pin) {
                let full_mv = battery_full_mv(&ui);
                if full_mv != last_cal_full_mv {
                    // User changed or reset battery calibration; allow percentage to move freely.
                    discharge_ratchet.reset();
                    last_cal_full_mv = full_mv;
                }
                let prev_charging = ui.get_battery_charging();
                let prev_shown_pct = ui.get_battery_raw_pct().clamp(0, 100) as u8;
                let (mut bat_mv, mut raw_pct) = battery.update(adc_mv, full_mv);
                // Detector uses the raw reading: the EMA would blunt the fast plug/unplug step.
                let charging = charge_detector.update(adc_mv.saturating_mul(2));

                if prev_charging && !charging {
                    // USB unplugged: snap the EMA directly to the real resting cell voltage so
                    // the level shows straight away instead of ticking down over ~80 s.
                    let (snapped_mv, snapped_pct) = battery.snap(adc_mv, full_mv);
                    bat_mv = snapped_mv;
                    raw_pct = snapped_pct;
                    charge_anchor = None;
                    discharge_ratchet.reset();
                    println!(
                        "Metis Mesh OS: USB unplugged, resting {}.{:02} V ({}%)",
                        bat_mv / 1000,
                        (bat_mv % 1000) / 10,
                        raw_pct
                    );
                } else if !prev_charging && charging {
                    // USB plugged in: anchor to the true resting % so TP4065B IR-drop boost
                    // doesn't falsely shoot the percentage straight to 100% in 30 seconds.
                    // The percentage is not shown on screen while charging (bolt only).
                    charge_anchor = Some((prev_shown_pct, Instant::now()));
                    discharge_ratchet.reset();
                }
                if charging != prev_charging {
                    last_charge_edge = Instant::now();
                }

                let shown_pct = match (charging, charge_anchor) {
                    (true, Some((base_pct, started_at))) => {
                        let max_pct = base_pct
                            .saturating_add((started_at.elapsed().as_secs() / 60).min(100) as u8)
                            .min(100);
                        discharge_ratchet.update(raw_pct.min(max_pct), true)
                    }
                    _ => discharge_ratchet.update(raw_pct, charging),
                };

                if charging != prev_charging {
                    println!(
                        "Metis Mesh OS: battery trend -> {} ({}.{:02} V, {}%)",
                        if charging { "charging" } else { "not charging" },
                        bat_mv / 1000,
                        (bat_mv % 1000) / 10,
                        shown_pct
                    );
                }
                ui.set_battery_charging(charging);
                ui.set_battery_raw_pct(shown_pct as i32);
                ui.set_battery_v(SharedString::from(format!(
                    "{}.{:02} V",
                    bat_mv / 1000,
                    (bat_mv % 1000) / 10
                )));
                publish_calibration(&ui, bat_mv, charging, last_charge_edge.elapsed().as_secs());
                let companion_chs = {
                    let extra = extra_channels.borrow();
                    let rows: alloc::vec::Vec<(&str, [u8; 16])> = extra
                        .iter()
                        .map(|c| (c.name.as_str(), c.secret.0))
                        .collect();
                    companion_channels(&public_secret, &rows)
                };
                send_companion_snapshot(
                    &ui.get_node_name().as_str(),
                    &identity,
                    &active_radio_cfg,
                    bat_mv,
                    companion_chs,
                );
            }
        }

        // Auto-clear #Public unread badges when the user unlocks and actively views #Public.
        if (public_unread.get() > 0 || mention_unread.get() > 0)
            && !ui.get_locked()
            && ui.get_active_app().as_str() == "chat"
            && ui.get_open_conversation_id() == 0
        {
            public_unread.set(0);
            mention_unread.set(0);
            ui.set_unread_channels(0);
            ui.set_unread_mentions(0);
            ui.set_latest_rx_source(SharedString::new());
            ui.set_latest_rx_sender(SharedString::new());
            ui.set_latest_rx_body(SharedString::new());
            ui.set_latest_rx_count(0);
            let (preview, last_time) = {
                let msgs = public_messages.borrow();
                msgs.last()
                    .map(|m| {
                        (
                            format!("{}: {}", m.sender_name, m.body),
                            alloc::string::String::from(m.timestamp.as_str()),
                        )
                    })
                    .unwrap_or_else(|| {
                        (
                            alloc::string::String::from("MeshCore #Public channel"),
                            alloc::string::String::new(),
                        )
                    })
            };
            refresh_public_conv(&ui, &preview, &last_time, 0);
        }

        // microSD heartbeat: mounts a newly inserted card, drops a removed one.
        if last_sd_poll.elapsed() >= Duration::from_secs(3) {
            if let Some(service) = sd.as_mut() {
                // Live `save_to_sd` toggle: when archiving turns on with a card already mounted,
                // catch the archives up now instead of waiting for the next mount.
                let archive_enabled = ui.get_save_to_sd();
                if archive_enabled && !sd_archive_enabled && service.is_mounted() {
                    if let Ok(n) = sd_msg_archive.sync_mount(service) {
                        println!("Metis Mesh OS: SD message archive synced ({n} records)");
                    }
                    if let Ok(n) = sd_contact_archive.sync_mount(service) {
                        println!("Metis Mesh OS: SD contact archive synced ({n} records)");
                    }
                }
                sd_archive_enabled = archive_enabled;
                match service.poll() {
                    sd::SdEvent::Mounted => {
                        println!(
                            "Metis Mesh OS: microSD mounted ({} MB)",
                            service.capacity_bytes() / (1024 * 1024)
                        );
                        ui.set_sd_card_mounted(true);
                        ui.set_sd_needs_format(false);
                        publish_sd_usage(&ui, Some(service));
                        // Battery history and archives come from the card only when the user has
                        // enabled SD storage. Otherwise the card is detected but not read.
                        if !archive_enabled {
                            println!("Metis Mesh OS: microSD archives off (save_to_sd disabled)");
                        }
                        // Internal flash is the primary battery history. The card only seeds
                        // history when flash has none (e.g. the card carried the log before this
                        // firmware), and only when SD storage is enabled.
                        if archive_enabled {
                            match history::load_from(service) {
                                Ok(samples) => {
                                    if battery_samples.is_empty() && !samples.is_empty() {
                                        let keep_from = samples.len().saturating_sub(144);
                                        battery_samples = samples[keep_from..].to_vec();
                                        println!(
                                            "Metis Mesh OS: battery history seeded from microSD ({} samples)",
                                            samples.len()
                                        );
                                    }
                                }
                                Err(e) => println!("Metis Mesh OS: battery history unreadable ({:?})", e),
                            }
                        }
                        let summary = history::summarize(&battery_samples);
                        ui.set_battery_has_data(!summary.graph.is_empty());
                        ui.set_battery_graph_img(metis_mesh_ui::graph_img::render_polyline_image(
                            &summary.graph,
                            244,
                            72,
                            metis_mesh_ui::graph_img::ACCENT_CYAN,
                            32,
                        ));
                        ui.set_battery_awake_cycles(summary.stats.awake_cycles as i32);
                        ui.set_battery_screen_on_pct(i32::from(summary.stats.screen_on_pct));
                        ui.set_battery_sleep_pct(i32::from(summary.stats.sleep_pct));
                        if archive_enabled {
                            if let Ok(n) = sd_msg_archive.sync_mount(service) {
                                println!("Metis Mesh OS: SD message archive synced ({n} records)");
                            }
                            if let Ok(n) = sd_contact_archive.sync_mount(service) {
                                println!("Metis Mesh OS: SD contact archive synced ({n} records)");
                            }
                        }
                        match service.load_emoji_pack() {
                            Some(raw) => match metis_mesh_core::emoji_pack::EmojiPack::from_bytes(raw) {
                                Ok(pack) => {
                                    let raw_bytes = pack.as_bytes();
                                    // Internal storage is the source of truth: the SD copy only
                                    // seeds an empty flash cache. A different SD pack never
                                    // replaces the one already in /flash.
                                    let flash_has_cache = peek_emoji_pack_flash(&mut kv).is_some();
                                    if !flash_has_cache {
                                        match save_emoji_pack_flash(&mut kv, raw_bytes) {
                                            Ok(info) => {
                                                println!(
                                                    "Metis Mesh OS: cached emoji.pack to internal flash ({} KB)",
                                                    info.len / 1024
                                                );
                                                publish_flash_usage(&ui, &mut flash_fs);
                                            }
                                            Err(e) => println!(
                                                "Metis Mesh OS: could not cache emoji.pack to flash ({:?})",
                                                e
                                            ),
                                        }
                                    }
                                    if !emoji_registry.borrow().has_pack() {
                                        println!(
                                            "Metis Mesh OS: loaded emoji.pack from SD ({} glyphs, {}px, {} KB in PSRAM)",
                                            pack.glyph_count(),
                                            pack.px(),
                                            pack.byte_len() / 1024
                                        );
                                        emoji_registry.borrow_mut().set_pack(pack);
                                        ui.set_emoji_pack_loaded(true);
                                        ui.set_emoji_picker_cat(0);
                                        let entries = emoji_registry.borrow().picker_entries(0);
                                        ui.set_emoji_picker_items(ModelRc::new(VecModel::from(entries)));
                                    }
                                }
                                Err(e) => println!("Metis Mesh OS: invalid emoji.pack on SD ({:?})", e),
                            },
                            None => {
                                if !emoji_registry.borrow().has_pack() {
                                    println!("Metis Mesh OS: no emoji.pack on flash or SD; using built-in emojis");
                                }
                            }
                        }

                        // Auto-cache any valid language (.lpk) and theme (.the/.theme) packs from
                        // microSD (/LANG/ and /THEMES/) into internal /flash/ so they persist even
                        // when the SD card is removed.
                        let (lang_imp, theme_imp) = if let Some(sd_ref) = sd.as_mut() {
                            packs::import_from_sd(sd_ref, &mut flash_fs)
                        } else {
                            (0, 0)
                        };
                        if lang_imp > 0 || theme_imp > 0 {
                            publish_flash_usage(&ui, &mut flash_fs);
                            let lang_names = packs::list_lang_packs(&mut flash_fs);
                            let theme_names = packs::list_theme_packs(&mut flash_fs);
                            ui.set_installed_lang_packs(ModelRc::new(VecModel::from(
                                lang_names
                                    .iter()
                                    .map(|n| SharedString::from(n.as_str()))
                                    .collect::<alloc::vec::Vec<_>>(),
                            )));
                            ui.set_installed_theme_packs(ModelRc::new(VecModel::from(
                                theme_names
                                    .iter()
                                    .map(|n| SharedString::from(n.as_str()))
                                    .collect::<alloc::vec::Vec<_>>(),
                            )));
                            let active_lang = packs::load_lang_pack(&mut flash_fs, &last_language);
                            apply_lang_pack(&ui, active_lang.as_ref());
                            let active_theme =
                                packs::load_theme_pack(&mut flash_fs, &last_theme_pack);
                            apply_theme_pack(&ui, active_theme.as_ref());
                        }
                        // Refresh Metis Market & App Drawer so SD-hosted apps, Move to SD/Flash
                        // buttons, and /sd/MARKET/ sideloads appear immediately on SD mount.
                        market_rt.rescan_and_sync(&ui, &launcher_apps, &mut flash_fs, sd.as_mut());
                    }
                    sd::SdEvent::Unreadable => {
                        // A card is present but has no FAT volume. The Files app offers to format it.
                        println!("Metis Mesh OS: microSD present but unreadable (needs format)");
                        ui.set_sd_card_mounted(false);
                        ui.set_sd_needs_format(true);
                        publish_sd_usage(&ui, None);
                    }
                    sd::SdEvent::Removed => {
                        println!("Metis Mesh OS: microSD removed");
                        ui.set_sd_needs_format(false);
                        sd_msg_archive.reset();
                        sd_contact_archive.reset();
                        ui.set_sd_card_mounted(false);
                        publish_sd_usage(&ui, None);
                        market_rt.rescan_and_sync(&ui, &launcher_apps, &mut flash_fs, None);
                    }
                    sd::SdEvent::NoChange => {}
                }
            }
            // Stamp AFTER poll() finishes so slow SD ops can never trigger back-to-back polls.
            last_sd_poll = Instant::now();
        }

        // Persist user-joined channels to internal flash (`kv` partition) on add/remove.
        if channels_dirty.replace(false) {
            let snapshot: alloc::vec::Vec<StoredChannel> = extra_channels
                .borrow()
                .iter()
                .map(|c| StoredChannel {
                    name: c.name.clone(),
                    secret: c.secret.0,
                    is_private: c.is_private,
                })
                .collect();
            match save_channels(&mut kv, &snapshot) {
                Ok(()) => println!(
                    "Metis Mesh OS: saved {} channel(s) to internal flash",
                    snapshot.len()
                ),
                Err(e) => println!("Metis Mesh OS: failed to save channels ({e:?})"),
            }
        }

        // Files app actions. Each one runs here, outside any Slint callback.
        if let Some(action) = pending_file_action.borrow_mut().take() {
            let mut needs_refresh = false;
            match action {
                FileAction::OpenPath(path) => {
                    if files::split(&path).is_some() {
                        current_files_path = path;
                        needs_refresh = true;
                    }
                }
                FileAction::NavigateUp => {
                    current_files_path = files::parent(&current_files_path);
                    needs_refresh = true;
                }
                FileAction::OpenDir(id) => {
                    if let Some(entry) = current_listing.get(id as usize) {
                        if entry.is_dir {
                            current_files_path = files::join(&current_files_path, &entry.name);
                            needs_refresh = true;
                        }
                    }
                }
                FileAction::DeleteEntry(id) => {
                    if let Some(entry) = current_listing.get(id as usize).cloned() {
                        match files::delete(
                            &current_files_path,
                            &entry.name,
                            entry.is_dir,
                            &mut flash_fs,
                            sd.as_mut(),
                        ) {
                            Ok(()) => {
                                show_toast(&ui, "success", "Deleted", &entry.name);
                                needs_refresh = true;
                            }
                            Err(msg) => show_toast(&ui, "error", "Delete Failed", &msg),
                        }
                    }
                }
                FileAction::RenameEntry(id, new_name) => {
                    if let Some(entry) = current_listing.get(id as usize).cloned() {
                        match files::rename(
                            &current_files_path,
                            &entry.name,
                            &new_name,
                            entry.is_dir,
                            &mut flash_fs,
                            sd.as_mut(),
                        ) {
                            Ok(()) => {
                                show_toast(&ui, "success", "Renamed", new_name.trim());
                                needs_refresh = true;
                            }
                            Err(msg) => show_toast(&ui, "error", "Rename Failed", &msg),
                        }
                    }
                }
                FileAction::FormatCard => {
                    if sd.is_some() {
                        ui.set_sd_formatting(true);
                        format_card_next = true;
                    } else {
                        show_toast(&ui, "error", "Format Failed", "No microSD card inserted.");
                    }
                }
                FileAction::FormatFlash => {
                    ui.set_flash_formatting(true);
                    format_flash_next = true;
                }
            }
            if needs_refresh {
                publish_flash_usage(&ui, &mut flash_fs);
                ui.set_sd_current_path(SharedString::from(current_files_path.as_str()));
                let mut ui_entries = alloc::vec::Vec::new();
                match files::list(&current_files_path, &mut flash_fs, sd.as_mut()) {
                    Ok(list) => {
                        for (idx, e) in list.iter().enumerate() {
                            ui_entries.push(SdEntry {
                                id: idx as i32,
                                name: SharedString::from(e.name.as_str()),
                                is_dir: e.is_dir,
                                size_label: SharedString::from(
                                    if e.is_dir {
                                        alloc::string::String::from("Folder")
                                    } else {
                                        format_bytes_label(u64::from(e.size))
                                    }
                                    .as_str(),
                                ),
                                item_count: 0,
                            });
                        }
                        current_listing = list;
                    }
                    Err(msg) => {
                        current_listing.clear();
                        show_toast(&ui, "error", "Can't Open Folder", &msg);
                    }
                }
                ui.set_sd_entries(ModelRc::new(VecModel::from(ui_entries)));
            }
        }

        // Auto-dismiss transient Market status banner after its deadline (unless still syncing).
        if let Some(deadline) = market_banner_until {
            if Instant::now() >= deadline && !ui.get_market_syncing() {
                ui.set_market_status_banner(SharedString::new());
                ui.set_market_status_is_error(false);
                market_banner_until = None;
            }
        }

        // Metis Market & .mapp runtime host actions (out-of-line in `apps::handle_action`).
        // Refresh the catalog whenever Market is opened with Wi-Fi, and when
        // Wi-Fi connects while Market is already on screen. The sync result
        // queues in-place updates; nothing downloads from other apps.
        let market_open_now = ui.get_active_app().as_str() == "market";
        let wifi_up = ui.get_wifi_status().as_str().starts_with("Connected:");
        let opened_market = market_open_now && !market_was_open;
        let wifi_just_up = wifi_up && !market_wifi_was_up;
        if market_open_now
            && wifi_up
            && (opened_market || wifi_just_up)
            && !ui.get_market_syncing()
            && pending_market_action.borrow().is_none()
        {
            *pending_market_action.borrow_mut() = Some(apps::MarketAction::Refresh);
        }
        market_was_open = market_open_now;
        market_wifi_was_up = wifi_up;

        // Swept spectrum: owns the radio while the Spectrum app is open and
        // scanning (mesh RX/TX below is gated on `spec_owns_radio`). Opening
        // the app auto-starts a scan; closing it or pressing Stop restores
        // the mesh configuration and continuous RX.
        let spectrum_running =
            market_open_now && ui.get_market_active_app_id().as_str() == "spectrum";
        let spec_owns_radio = spectrum_step(
            &mut spec_state,
            &mut spec_open,
            &mut spec_scanning,
            spec_width,
            spec_view,
            &mut spec_center_hz,
            &mut spec_pos,
            &mut spec_err_logged,
            spectrum_running,
            active_radio_cfg,
            &mut radio,
        );

        // 1 Hz live auto-refresh while a `.mapp` app is open (live GPS skyplot/coords, RF spectrum, etc.).
        if market_rt.running.is_some()
            && market_open_now
            && last_mapp_tick.elapsed() >= Duration::from_secs(1)
        {
            last_mapp_tick = Instant::now();
            if spec_scanning {
                spec_state.push_waterfall_row();
            }
            if pending_market_action.borrow().is_none() {
                *pending_market_action.borrow_mut() = Some(apps::MarketAction::AppEvent(0));
            }
        }

        if let Some(action) = pending_market_action.borrow_mut().take() {
            run_market_action(
                action,
                &ui,
                &mut market_rt,
                &mut flash_fs,
                &mut sd,
                latest_gps_fix,
                &latest_skyplot,
                smoothed_rssi_dbm,
                smoothed_snr_x10,
                &public_messages,
                &transfer_state,
                &transfer_events,
                &heard_nodes,
                tx_flood_total,
                tx_direct_total,
                rx_flood_total,
                rx_direct_total,
                &pending_signal_probe,
                &pending_advert,
                &launcher_apps,
                &mut spec_state,
                spec_open,
                &mut spec_scanning,
                &mut spec_width,
                &mut spec_view,
                &mut spec_center_hz,
                &mut spec_pos,
                &mut spec_err_logged,
                active_radio_cfg,
                &mut radio,
                &airtime,
            );
        }

        // Wi-Fi & Bluetooth LE: react immediately to live toggles from Quick Settings or
        // Settings > Connections, and drain async scan/connect events from `wireless_task`.
        let cur_wifi_on = ui.get_wifi_on();
        if cur_wifi_on != last_wifi_on {
            last_wifi_on = cur_wifi_on;
            if cur_wifi_on {
                ui.set_wifi_status(SharedString::from("Starting Wi-Fi…"));
            } else {
                ui.set_wifi_scanning(false);
                ui.set_wifi_status(SharedString::from(""));
            }
            wireless::send_cmd(wireless::WirelessCmd::SetWifiEnabled {
                enabled: cur_wifi_on,
                saved_ssid: alloc::string::String::from(ui.get_wifi_ssid().as_str()),
                saved_passphrase: alloc::string::String::from(
                    ui.get_wifi_saved_passphrase().as_str(),
                ),
            });
        }
        let cur_language = ui.get_language();
        if cur_language.as_str() != last_language.as_str() {
            last_language = alloc::string::String::from(cur_language.as_str());
            let pack = packs::load_lang_pack(&mut flash_fs, &last_language);
            apply_lang_pack(&ui, pack.as_ref());
        }
        let cur_theme_pack = ui.get_theme_pack();
        if cur_theme_pack.as_str() != last_theme_pack.as_str() {
            last_theme_pack = alloc::string::String::from(cur_theme_pack.as_str());
            let pack = packs::load_theme_pack(&mut flash_fs, &last_theme_pack);
            apply_theme_pack(&ui, pack.as_ref());
        }
        let cur_bt_pin = parse_bt_pin(ui.get_bt_pin().as_str());
        if cur_bt_pin != last_bt_pin {
            last_bt_pin = cur_bt_pin;
            wireless::send_cmd(wireless::WirelessCmd::SetBtPin { pin: cur_bt_pin });
        }
        let cur_bt_on = ui.get_bt_on();
        let cur_bt_companion = ui.get_bt_companion_ble();
        if cur_bt_on != last_bt_on || (cur_bt_on && cur_bt_companion != last_bt_companion) {
            last_bt_on = cur_bt_on;
            last_bt_companion = cur_bt_companion;
            if cur_bt_on {
                ui.set_bt_status(SharedString::from("Starting BLE…"));
            } else {
                ui.set_bt_scanning(false);
                ui.set_bt_status(SharedString::from(""));
            }
            wireless::send_cmd(wireless::WirelessCmd::SetBtEnabled {
                enabled: cur_bt_on,
                companion_ble: cur_bt_companion,
                device_name: alloc::string::String::from(ui.get_node_name().as_str()),
            });
        }
        drain_wireless_events(
            &ui,
            &mut kv,
            &pending_wifi_pass,
            &mut wifi_connected_toast_sent,
            &mut market_rt,
            &mut market_banner_until,
            &launcher_apps,
            &mut flash_fs,
            &mut sd,
            &mut transfer_state,
            &mut map_state,
            &mut contact_store,
            &mut sd_contact_archive,
            &mut heard_contacts,
            contacts_filter,
            contacts_sort,
            &contacts_search,
            &mut contacts_page,
        );

        // Battery history: record every 2 minutes, OR immediately (rate-limited to 15 s)
        // when charging state changes or battery percentage moves by >= 5% so unplug/plug
        // events and real discharge drops show up promptly on the Battery Stats graph.
        let cur_batt_pct = ui.get_battery_pct().clamp(0, 100) as u8;
        let cur_charging = ui.get_battery_charging();
        let last_sample = battery_samples.last();
        let significant_change = last_sample.is_some_and(|prev| {
            prev.charging != cur_charging || prev.pct.abs_diff(cur_batt_pct) >= 5
        });
        let due_periodic = last_history_write.elapsed() >= history::SAMPLE_INTERVAL;
        let due_event =
            significant_change && last_history_write.elapsed() >= history::MIN_EVENT_SAMPLE_INTERVAL;
        if due_periodic || due_event {
            last_history_write = Instant::now();
            let sample = metis_mesh_core::battery::BatterySample {
                pct: cur_batt_pct,
                charging: cur_charging,
                // The firmware does not enter deep sleep, so it is always awake here.
                awake: true,
                screen_on: !ui.get_screen_asleep(),
            };
            // Internal flash is the primary history store. The card gets a mirror only when
            // the user has enabled `save_to_sd` and a card is mounted.
            match history::record_to(&mut flash_fs, sample) {
                Ok(discarded) if discarded > 0 => println!(
                    "Metis Mesh OS: battery history appended (recovered {discarded} torn bytes)"
                ),
                Ok(_) => {}
                Err(e) => println!("Metis Mesh OS: battery history write failed ({:?})", e),
            }
            if ui.get_save_to_sd() {
                if let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) {
                    if let Err(e) = history::record_to(service, sample) {
                        println!("Metis Mesh OS: battery history SD mirror failed ({:?})", e);
                    }
                }
            }
            if battery_samples.len() >= 144 {
                battery_samples.remove(0);
            }
            battery_samples.push(sample);
            let summary = history::summarize(&battery_samples);
            ui.set_battery_has_data(!summary.graph.is_empty());
            ui.set_battery_graph_img(metis_mesh_ui::graph_img::render_polyline_image(
                &summary.graph,
                244,
                72,
                metis_mesh_ui::graph_img::ACCENT_CYAN,
                32,
            ));
            ui.set_battery_awake_cycles(summary.stats.awake_cycles as i32);
            ui.set_battery_screen_on_pct(i32::from(summary.stats.screen_on_pct));
            ui.set_battery_sleep_pct(i32::from(summary.stats.sleep_pct));
        }

        // Poll live GNSS fix from UART1 task -> update wall clock + first-fix LoRa preset auto-detect.
        // Live GPS UI is now served by the standalone `GPS.MAP` app via `HostTelemetry`.
        if let Some(fix) = gps::GPS_FIX.try_take() {
            latest_gps_fix = Some(fix);
            if let Some(unix) = fix.utc_unix_secs {
                wall_clock = Some((unix, Instant::now(), 2));
                rtc_save_wall_clock(&rtc, unix);
                apply_clock_to_ui(&ui, unix);
            }
        }
        // Capture latest decoded GNSS constellation skyplot for `GPS.MAP`.
        if let Some(sky) = gps::GPS_SKYPLOT.try_take() {
            latest_skyplot = Some(sky);
        }
        if let Some(fix) = latest_gps_fix {
            if fix.has_fix && (!ui.get_lora_preset_locked() || gps_detect_requested.get()) {
                gps_detect_requested.set(false);
                if let Some(preset) = preset_for_location(fix.lat_deg, fix.lon_deg) {
                    ui.set_lora_preset(SharedString::from(preset.name));
                    ui.set_freq_mhz(SharedString::from(preset.freq_mhz));
                    ui.set_bw_khz(SharedString::from(preset.bw_khz));
                    ui.set_sf_val(SharedString::from(preset.sf_val));
                    ui.set_cr_val(SharedString::from(preset.cr_val));
                    ui.set_tx_dbm_str(SharedString::from(preset.tx_dbm_str));
                    ui.set_lora_preset_locked(true);
                    println!(
                        "Metis Mesh OS: GPS auto-selected preset '{}' ({} MHz)",
                        preset.name, preset.freq_mhz
                    );
                    show_toast(
                        &ui,
                        "success",
                        "GPS Preset Selected",
                        &format!("{} ({} MHz)", preset.name, preset.freq_mhz),
                    );
                } else {
                    ui.set_lora_preset_locked(true);
                    show_toast(
                        &ui,
                        "warn",
                        "GPS Region Unknown",
                        "Keeping current LoRa preset.",
                    );
                }
            }
        }

        // Persist settings changes (debounced, see SettingsDebouncer above).
        if last_settings_check.elapsed() >= Duration::from_millis(250) {
            last_settings_check = Instant::now();
            let snapshot = read_settings(&ui, backlight_mode().into());
            audio::set_prefs(AudioPrefs::from_settings(&snapshot));
            focus.set_scroll_speed(snapshot.trackball_scroll_speed);

            // Live-reconfigure SX1262 whenever LoRa preset / RF settings change.
            let desired_cfg = RadioConfig::from_settings(
                &snapshot.freq_mhz,
                &snapshot.bw_khz,
                &snapshot.sf_val,
                &snapshot.cr_val,
                &snapshot.tx_dbm_str,
            );
            if desired_cfg != active_radio_cfg {
                if spec_owns_radio {
                    // Spectrum owns the modem; the retune lands on scan stop.
                    active_radio_cfg = desired_cfg;
                } else if let Some(r) = radio.as_mut() {
                    match r.apply_config(desired_cfg).and_then(|()| r.start_rx()) {
                        Ok(()) => {
                            active_radio_cfg = desired_cfg;
                            println!(
                                "Metis Mesh OS: SX1262 retuned -> {} Hz SF{} BW {} Hz {} dBm",
                                desired_cfg.freq_hz,
                                desired_cfg.sf,
                                desired_cfg.bw_hz,
                                desired_cfg.tx_dbm
                            );
                            show_toast(
                                &ui,
                                "info",
                                "Radio Retuned",
                                &format!(
                                    "{} MHz · SF{} · BW {}",
                                    snapshot.freq_mhz, snapshot.sf_val, snapshot.bw_khz
                                ),
                            );
                        }
                        Err(e) => {
                            println!("Metis Mesh OS: SX1262 retune failed ({e:?})");
                            show_toast(&ui, "error", "Radio Retune Failed", &format!("{e:?}"));
                        }
                    }
                } else {
                    active_radio_cfg = desired_cfg;
                }
            }

            let now = Instant::now().as_millis();
            if let Some(to_save) = settings_debouncer.observe(now, &snapshot) {
                if save_settings(&mut kv, &to_save).is_ok() {
                    settings_debouncer.on_saved();
                }
            }
        }

        // Refresh top-bar & lock-screen clock every 5 seconds once synced from GPS or mesh.
        if last_clock_ui_update.elapsed() >= Duration::from_secs(5) {
            last_clock_ui_update = Instant::now();
            if let Some((base_unix, synced_at, _)) = wall_clock {
                let now_unix = base_unix.saturating_add(synced_at.elapsed().as_secs() as u32);
                apply_clock_to_ui(&ui, now_unix);
                let tz = parse_tz_offset_secs(ui.get_timezone().as_str()) as i64;
                let cur_day = (now_unix as i64 + tz).div_euclid(86_400);
                let use_24h_now = ui.get_use_24h();
                if pkt_day_num.is_some_and(|prev| prev != cur_day) {
                    pkt_slots = [0; 48];
                    packets_heard_total = 0;
                    pkt_day_num = Some(cur_day);
                    ui.set_packets_heard(0);
                    apply_pkt_graph_to_ui(&ui, &pkt_slots);
                } else if use_24h_now != last_pkt_use_24h {
                    last_pkt_use_24h = use_24h_now;
                    apply_pkt_graph_to_ui(&ui, &pkt_slots);
                }
            }
        }

        // Outgoing channel message TX (#Public or any user-joined channel).
        // Deferred (not dropped) while the spectrum sweep owns the radio.
        if let Some(body) = if spec_owns_radio {
            None
        } else {
            pending_chat_tx.borrow_mut().take()
        } {
            let active_conv_id = ui.get_open_conversation_id().max(0);
            let (tx_secret, tx_channel_tag) = if active_conv_id == 0 {
                (public_secret, alloc::string::String::from("#Public"))
            } else {
                extra_channels
                    .borrow()
                    .iter()
                    .find(|c| c.id == active_conv_id)
                    .map(|c| (c.secret, c.name.clone()))
                    .unwrap_or_else(|| (public_secret, alloc::string::String::from("#Public")))
            };
            let sender = ui.get_node_name();
            let ts = match wall_clock {
                Some((base_unix, synced_at, _)) => {
                    base_unix.saturating_add(synced_at.elapsed().as_secs() as u32)
                }
                None => (Instant::now().as_secs() & 0xFFFF_FFFF) as u32,
            };
            let time_label = if ts >= 1_700_000_000 {
                let tz = parse_tz_offset_secs(ui.get_timezone().as_str());
                format_time_hm(ts, tz, ui.get_use_24h())
            } else {
                alloc::string::String::from("now")
            };
            let grp = GroupMessage {
                timestamp: ts,
                txt_type: 0,
                sender: alloc::string::String::from(sender.as_str()),
                body: body.clone(),
            };
            let payload = grp.encrypt(&tx_secret);
            let pkt = Packet::new(RouteType::Flood, PayloadType::GrpTxt, payload);
            let tx_hash = pkt.dedup_hash();
            let id = next_msg_id.get();
            next_msg_id.set(id + 1);
            // Optimistic UI: show the outgoing bubble immediately before blocking on LoRa TX.
            let mut stored = StoredMessage {
                id: id as u32,
                conversation_id: active_conv_id as u32,
                timestamp_s: ts,
                outgoing: true,
                tx_ok: true,
                has_self_mention: false,
                hops: 0,
                byte_len: body.len().min(u16::MAX as usize) as u16,
                rssi_dbm: 0,
                snr_x10: 0,
                sender_name: alloc::string::String::from(sender.as_str()),
                body: body.clone(),
                channel_tag: tx_channel_tag,
                time_label: time_label.clone(),
            };
            let mut item = stored_message_to_item(&stored, &emoji_registry.borrow(), ui.get_node_name().as_str());
            item.status = SharedString::from("sending");
            if active_conv_id == 0 {
                let mut msgs = public_messages.borrow_mut();
                if msgs.len() >= 64 {
                    msgs.remove(0);
                }
                msgs.push(item);
                if ui.get_open_conversation_id() == 0 {
                    sync_public_messages_to_ui(&ui, &msgs, public_visible_limit.get());
                }
            } else {
                let mut chs = extra_channels.borrow_mut();
                if let Some(ch) = chs.iter_mut().find(|c| c.id == active_conv_id) {
                    if ch.messages.len() >= 64 {
                        ch.messages.remove(0);
                    }
                    ch.messages.push(item);
                    if ui.get_open_conversation_id() == active_conv_id {
                        sync_public_messages_to_ui(&ui, &ch.messages, DEFAULT_VISIBLE_MESSAGES);
                    }
                }
            }
            // Render one frame right away so the user sees their bubble with zero TX wait.
            slint::platform::update_timers_and_animations();
            window.draw_if_needed(|renderer| {
                frame_buffer.render_and_flush(renderer);
            });

            let mut tx_ok = false;
            match (radio.as_mut(), pkt.encode()) {
                (Some(r), Ok(wire)) => {
                    match r.transmit(&wire) {
                        Ok(()) => {
                            tx_ok = true;
                            airtime.note_tx(r.config().estimate_airtime_ms(wire.len()));
                            dedup.check_and_insert(tx_hash);
                            tx_flood_total += 1;
                            println!(
                                "Metis Mesh OS: LoRa TX #Public ({} B, ~{} ms): {}",
                                wire.len(),
                                r.config().estimate_airtime_ms(wire.len()),
                                body
                            );
                        }
                        Err(e) => {
                            airtime.note_err();
                            println!("Metis Mesh OS: LoRa TX #Public failed ({e:?})");
                            show_toast(&ui, "error", "Message TX Failed", &format!("{e:?}"));
                        }
                    }
                }
                (None, _) => {
                    show_toast(&ui, "warn", "Radio Offline", "SX1262 did not initialize at boot.");
                }
                (_, Err(e)) => {
                    println!("Metis Mesh OS: #Public encode failed ({e:?})");
                }
            }
            if tx_ok {
                if recent_tx_hashes.len() >= 32 {
                    recent_tx_hashes.remove(0);
                }
                recent_tx_hashes.push((tx_hash, id, active_conv_id));
            }
            stored.tx_ok = tx_ok;
            // Keep byte_len as plaintext body size (not full on-air wire length).
            let _ = msg_store.append(&mut kv, &stored);
            if ui.get_save_to_sd() {
                if let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) {
                    let _ = sd_msg_archive.append_message(service, &stored);
                }
            }
            {
                let mut msgs = public_messages.borrow_mut();
                if let Some(last) = msgs.iter_mut().rev().find(|m| m.id == id) {
                    last.status = SharedString::from(if tx_ok { "sent" } else { "failed" });
                }
                if ui.get_open_conversation_id() == 0 {
                    sync_public_messages_to_ui(&ui, &msgs, public_visible_limit.get());
                }
            }
            refresh_public_conv(
                &ui,
                &format!("{}: {}", sender, body),
                time_label.as_str(),
                public_unread.get(),
            );
        }

        // Clear #Public chat history (RAM + internal flash ring).
        if pending_clear_history.replace(false) {
            public_messages.borrow_mut().clear();
            heard_logs.borrow_mut().clear();
            recent_tx_hashes.clear();
            public_unread.set(0);
            let _ = msg_store.clear(&mut kv);
            if ui.get_open_conversation_id() == 0 {
                ui.set_messages(ModelRc::new(VecModel::from(alloc::vec::Vec::<MessageItem>::new())));
            }
            refresh_public_conv(&ui, "MeshCore #Public channel — tap to chat", "", 0);
            show_toast(&ui, "info", "History Cleared", "#Public messages erased");
        }

        // Inline shared contact chip save (`[ + Add <Name> ]` / `[ + Add Contact ]`).
        if let Some((msg_id, name, key)) = pending_save_shared.borrow_mut().take() {
            // A shared real key identifies the node; only name-only shares fall
            // back to a name-derived key (which may never match the real node).
            let pk = parse_or_derive_pubkey(&key, &name);
            // Key-only shares get a key-derived label until the node's real
            // name is heard over the air and merged in.
            let display_name = if name.is_empty() {
                let short: alloc::string::String = key.chars().take(8).collect();
                if short.is_empty() {
                    alloc::string::String::from("Shared Contact")
                } else {
                    format!("Contact {short}")
                }
            } else {
                name.clone()
            };
            let already_saved = heard_contacts.iter().any(|(c, _, _)| c.public_key == pk);
            let stored = StoredContact {
                public_key: pk,
                name: display_name.clone(),
                role: 0,
                favorite: false,
                saved: true,
                claimed: false,
                deleted: false,
                rssi_dbm: 0,
                snr_x10: 0,
                hops: 0,
                last_seen_ts: (Instant::now().as_secs() & 0xFFFF_FFFF) as u32,
                location_e6: None,
            };
            let item = stored_contact_to_item(&stored);
            let inserted = !already_saved && heard_contacts.len() < 128;
            if inserted {
                heard_contacts.push((stored.clone(), item, Some(Instant::now())));
                if heard_nodes.len() < 128 {
                    heard_nodes.push((pk, NodeRole::Chat));
                }
                let _ = contact_store.upsert(&mut kv, &stored);
                if ui.get_save_to_sd() {
                    if let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) {
                        let _ = sd_contact_archive.append_contact(service, &stored);
                    }
                }
                ui.set_nodes_heard(heard_nodes.len() as i32);
                sync_contacts_to_ui(
                    &ui,
                    &heard_contacts,
                    contacts_filter,
                    contacts_sort,
                    &contacts_search,
                    &mut contacts_page,
                );
            }
            {
                let mut msgs = public_messages.borrow_mut();
                if let Some(m) = msgs.iter_mut().find(|m| m.id == msg_id) {
                    m.contact_saved = true;
                }
                if ui.get_open_conversation_id() == 0 {
                    ui.set_messages(ModelRc::new(VecModel::from(msgs.clone())));
                }
            }
            if already_saved {
                show_toast(&ui, "info", "Contact", "Already in Contacts");
            } else if inserted {
                show_toast(&ui, "success", "Contact Saved", &display_name);
            } else {
                show_toast(&ui, "info", "Contact", "Contacts list is full");
            }
        }

        // Persistent contact deletion (tombstone written to internal flash + optional SD).
        if let Some(del_node_id) = pending_delete_contact.take() {
            claims_dirty |= delete_contact(
                &ui, del_node_id, &mut heard_contacts, &mut heard_nodes, &mut contact_store,
                &mut kv, &mut sd, &mut sd_contact_archive, &mut admin, &identity, &mut rng,
                contacts_filter, contacts_sort, &contacts_search, &mut contacts_page,
            );
        }

        // Persistent manual contact addition.
        if let Some((raw_name, raw_key)) = pending_add_contact.borrow_mut().take() {
            add_manual_contact(
                &ui, raw_name, &raw_key, &mut heard_contacts, &mut heard_nodes, &mut contact_store,
                &mut kv, &mut sd, &mut sd_contact_archive, contacts_filter, contacts_sort,
                &contacts_search, &mut contacts_page,
            );
        }

        // Contacts filter / sort / search / pagination actions.
        if let Some((filt, sort, q)) = pending_contacts_filter.borrow_mut().take() {
            contacts_filter = filt;
            contacts_sort = sort;
            contacts_search = q;
            contacts_page = 0;
            sync_contacts_to_ui(
                &ui,
                &heard_contacts,
                contacts_filter,
                contacts_sort,
                &contacts_search,
                &mut contacts_page,
            );
        }
        let page_delta = pending_contacts_page_delta.take();
        if page_delta != 0 {
            if page_delta < 0 {
                contacts_page = contacts_page.saturating_sub(1);
            } else {
                contacts_page = contacts_page.saturating_add(1);
            }
            sync_contacts_to_ui(
                &ui,
                &heard_contacts,
                contacts_filter,
                contacts_sort,
                &contacts_search,
                &mut contacts_page,
            );
        }

        // Active Discover app (DISC.MAP host shell under Market): empty until Scan Now,
        // live NODE_DISCOVER_RESP collection, Add & Favorite persistence.
        let discover_open_now = ui.get_active_app().as_str() == "market"
            && ui.get_market_active_app_id().as_str() == "discover";
        if let Some(ro) = pending_discover_filter.take() {
            discover_repeaters_only = ro;
            sync_discover_to_ui(
                &ui,
                &discover_results,
                &heard_contacts,
                discover_repeaters_only,
                discover_scanning,
                discover_countdown,
            );
        }
        if let Some(node_id) = pending_discover_add.take() {
            handle_discover_add_or_fav(
                &ui,
                node_id,
                false,
                &discover_results,
                &mut heard_contacts,
                &mut contact_store,
                &mut kv,
                &mut sd,
                &mut sd_contact_archive,
                contacts_filter,
                contacts_sort,
                &contacts_search,
                &mut contacts_page,
                discover_repeaters_only,
                discover_scanning,
                discover_countdown,
            );
        }
        if let Some(node_id) = pending_discover_fav.take() {
            handle_discover_add_or_fav(
                &ui,
                node_id,
                true,
                &discover_results,
                &mut heard_contacts,
                &mut contact_store,
                &mut kv,
                &mut sd,
                &mut sd_contact_archive,
                contacts_filter,
                contacts_sort,
                &contacts_search,
                &mut contacts_page,
                discover_repeaters_only,
                discover_scanning,
                discover_countdown,
            );
        }
        if !spec_owns_radio && pending_discover_scan.take() {
            let can_probe = last_discover_probe
                .map(|t| t.elapsed() >= Duration::from_secs(3))
                .unwrap_or(true);
            if can_probe {
                last_discover_probe = Some(Instant::now());
                discover_results.clear();
                discover_scanning = true;
                discover_reprobed = false;
                discover_countdown = 15;
                last_discover_tick = Instant::now();
                send_discover_req(
                    &ui,
                    &mut radio,
                    &mut dedup,
                    &mut tx_direct_total,
                    &mut airtime,
                    &mut discover_scan_tag,
                    &discover_results,
                    &heard_contacts,
                    discover_repeaters_only,
                    discover_countdown,
                    false,
                );
            }
        }
        if discover_open_now && !discover_was_open {
            sync_discover_to_ui(
                &ui,
                &discover_results,
                &heard_contacts,
                discover_repeaters_only,
                discover_scanning,
                discover_countdown,
            );
        } else if discover_scanning && last_discover_tick.elapsed() >= Duration::from_secs(1) {
            last_discover_tick = Instant::now();
            if discover_countdown <= 1 {
                discover_countdown = 0;
                discover_scanning = false;
            } else {
                discover_countdown -= 1;
            }
            // One mid-scan re-probe (same tag) when the first probe heard nothing —
            // a single collided Direct request must not waste the whole 15 s scan.
            if discover_scanning
                && !discover_reprobed
                && discover_countdown <= 10
                && discover_results.is_empty()
            {
                discover_reprobed = true;
                last_discover_probe = Some(Instant::now());
                println!("Metis Mesh OS: Discover re-probe (no results yet, same tag)");
                send_discover_req(
                    &ui,
                    &mut radio,
                    &mut dedup,
                    &mut tx_direct_total,
                    &mut airtime,
                    &mut discover_scan_tag,
                    &discover_results,
                    &heard_contacts,
                    discover_repeaters_only,
                    discover_countdown,
                    true,
                );
            }
            if discover_open_now {
                sync_discover_to_ui(
                    &ui,
                    &discover_results,
                    &heard_contacts,
                    discover_repeaters_only,
                    discover_scanning,
                    discover_countdown,
                );
            }
        }
        discover_was_open = discover_open_now;

        // Device Info / Claim / Admin — kept out of the async main body for Xtensa L32R range.
        claims_dirty |= pump_device_info_and_admin(
            &ui,
            &identity,
            &mut kv,
            &mut rng,
            &mut radio,
            &mut dedup,
            &mut tx_flood_total,
            &mut airtime,
            wall_clock,
            latest_gps_fix.and_then(|f| f.location_e6()),
            &mut admin,
            &admin_events,
            &pending_info_open,
            &pending_info_action,
            &claim_target,
            &passphrase,
            &mut device_info_node,
            &mut heard_contacts,
            &discover_results,
            &mut contact_store,
            &mut sd,
            &mut sd_contact_archive,
            contacts_filter,
            contacts_sort,
            &contacts_search,
            &mut contacts_page,
            discover_repeaters_only,
            discover_scanning,
            discover_countdown,
            &mut admin_was_open,
            &mut pending_claim_prefix,
            &terminal_events,
            &mut terminal_state,
        );
        // Local Terminal quick commands that need main-loop actuators.
        if terminal_state.advert_request {
            terminal_state.advert_request = false;
            *pending_advert.borrow_mut() = Some(alloc::string::String::from("flood"));
        }
        if terminal_state.reboot_request {
            restart();
        }

        // Maps app: availability gate, tile downloads, viewport composition.
        pump_map(
            &ui,
            &mut map_state,
            &mut sd,
            &heard_contacts,
            latest_gps_fix
                .filter(|f| f.has_fix)
                .map(|f| (f.lat_deg, f.lon_deg)),
            &pending_map_download,
            &pending_map_refresh,
            &pending_map_filter,
            &pending_map_focus,
            &pending_map_pan,
        );

        // Transfer (BLE contact exchange) lifecycle: start/stop advertising
        // with the screen, 60 s screen timeout, confirm-before-save decisions.
        pump_transfer(
            &ui,
            &identity,
            &transfer_events,
            &mut transfer_state,
            &mut heard_contacts,
            &mut contact_store,
            &mut kv,
            &mut sd,
            &mut sd_contact_archive,
            contacts_filter,
            contacts_sort,
            &contacts_search,
            &mut contacts_page,
        );

        // SX1262 LoRa TX (queued Advertise) + non-blocking RX poll (single GPIO read when idle).
        // The advert stays queued while the spectrum sweep owns the radio.
        if let Some(mode) = if spec_owns_radio {
            None
        } else {
            pending_advert.borrow_mut().take()
        } {
            let is_flood = mode == "flood";
            let route = if is_flood { RouteType::Flood } else { RouteType::Direct };
            let name = ui.get_node_name();
            let ts = match wall_clock {
                Some((base_unix, synced_at, _)) => {
                    base_unix.saturating_add(synced_at.elapsed().as_secs() as u32)
                }
                None => (Instant::now().as_secs() & 0xFFFF_FFFF) as u32,
            };
            let payload = NodeAdvert::build_signed(
                &identity,
                ts,
                NodeRole::Chat,
                name.as_str(),
                latest_gps_fix.and_then(|f| f.location_e6()),
            );
            let pkt = Packet::new(route, PayloadType::Advert, payload);
            match (radio.as_mut(), pkt.encode()) {
                (Some(r), Ok(wire)) => match r.transmit(&wire) {
                    Ok(()) => {
                        dedup.check_and_insert(pkt.dedup_hash());
                        if is_flood {
                            tx_flood_total += 1;
                        } else {
                            tx_direct_total += 1;
                        }
                        let air_ms = r.config().estimate_airtime_ms(wire.len());
                        airtime.note_tx(air_ms);
                        println!(
                            "Metis Mesh OS: LoRa TX {} advert ({} B, ~{} ms)",
                            mode,
                            wire.len(),
                            air_ms
                        );
                        show_toast(
                            &ui,
                            "success",
                            if is_flood { "Flood Advert Sent" } else { "Zero-Hop Advert Sent" },
                            &format!("{} B on {} MHz", wire.len(), r.config().freq_hz / 1_000_000),
                        );
                    }
                    Err(e) => {
                        airtime.note_err();
                        println!("Metis Mesh OS: LoRa TX advert failed ({e:?})");
                        show_toast(&ui, "error", "Radio TX Failed", &format!("{e:?}"));
                    }
                },
                (None, _) => {
                    show_toast(&ui, "warn", "Radio Offline", "SX1262 did not initialize at boot.");
                }
                (_, Err(e)) => {
                    println!("Metis Mesh OS: advert encode failed ({e:?})");
                }
            }
        }

        if let Some(r) = radio.as_mut().filter(|_| !spec_owns_radio) {
            match r.poll_rx(&mut rx_buf) {
                Ok(Some(meta)) => {
                    airtime.note_rx(r.config().estimate_airtime_ms(meta.len));
                    // Smooth top-bar RSSI/SNR (75% previous + 25% new) so distant nodes don't
                    // make the signal bars flicker wildly between local and far repeaters.
                    let disp_rssi = match smoothed_rssi_dbm {
                        Some(prev) => (prev * 3 + meta.rssi_dbm) / 4,
                        None => meta.rssi_dbm,
                    };
                    let disp_snr = match smoothed_snr_x10 {
                        Some(prev) => (prev * 3 + meta.snr_x10) / 4,
                        None => meta.snr_x10,
                    };
                    smoothed_rssi_dbm = Some(disp_rssi);
                    smoothed_snr_x10 = Some(disp_snr);

                    ui.set_rssi_dbm(i32::from(disp_rssi));
                    let snr_whole = disp_snr / 10;
                    let snr_frac = (disp_snr % 10).abs();
                    let snr_sign = if disp_snr >= 0 { "+" } else { "" };
                    ui.set_snr_str(SharedString::from(
                        format!("{snr_sign}{snr_whole}.{snr_frac} dB").as_str(),
                    ));
                    // Map SNR (-15..+12 dB) -> 0..100% quality bar and 1..4 signal bars.
                    let snr_pct = ((i32::from(disp_snr) + 150) * 100 / 270).clamp(5, 100);
                    ui.set_snr_pct(snr_pct);
                    let bars = if disp_rssi >= -85 {
                        4
                    } else if disp_rssi >= -100 {
                        3
                    } else if disp_rssi >= -115 {
                        2
                    } else {
                        1
                    };
                    ui.set_signal_bars(bars);

                    match Packet::decode(&rx_buf[..meta.len]) {
                        Ok(pkt) => {
                            let is_dup = dedup.check_and_insert(pkt.dedup_hash());
                            if matches!(pkt.route, RouteType::Flood | RouteType::TransportFlood) {
                                rx_flood_total += 1;
                            } else {
                                rx_direct_total += 1;
                            }
                            println!(
                                "Metis Mesh OS: LoRa RX {:?}/{:?} {} B (RSSI {} dBm, SNR {}{}.{} dB, hops={}, dup={})",
                                pkt.route,
                                pkt.payload_type,
                                meta.len,
                                meta.rssi_dbm,
                                snr_sign,
                                snr_whole,
                                snr_frac,
                                pkt.path.len(),
                                is_dup
                            );
                            if !is_dup && pkt.payload_type == PayloadType::Advert {
                                match NodeAdvert::parse_and_verify(&pkt.payload) {
                                    Ok(adv) => {
                                        if adv.timestamp >= 1_700_000_000
                                            && !matches!(wall_clock, Some((_, _, 2)))
                                        {
                                            if let Some(consensus) = record_peer_clock_vote(
                                                &mut peer_clock_votes,
                                                adv.public_key,
                                                adv.timestamp,
                                            ) {
                                                wall_clock = Some((consensus, Instant::now(), 1));
                                                rtc_save_wall_clock(&rtc, consensus);
                                                apply_clock_to_ui(&ui, consensus);
                                                println!(
                                                    "Metis Mesh OS: clock synced from mesh consensus (unix={})",
                                                    consensus
                                                );
                                            } else if !matches!(wall_clock, Some((_, _, 1))) {
                                                wall_clock = Some((adv.timestamp, Instant::now(), 0));
                                                apply_clock_to_ui(&ui, adv.timestamp);
                                            }
                                        }
                                        if let Some(slot) = heard_nodes
                                            .iter_mut()
                                            .find(|(pk, _)| *pk == adv.public_key)
                                        {
                                            slot.1 = adv.role;
                                        } else if heard_nodes.len() < 128 {
                                            heard_nodes.push((adv.public_key, adv.role));
                                        }
                                        let repeaters = heard_nodes
                                            .iter()
                                            .filter(|(_, role)| *role == NodeRole::Repeater)
                                            .count() as i32;
                                        ui.set_nodes_heard(heard_nodes.len() as i32);
                                        ui.set_repeaters_heard(repeaters);

                                        // Upsert into live + persistent Contacts list.
                                        let display_name = if adv.name.is_empty() {
                                            format!(
                                                "Node-{:02X}{:02X}",
                                                adv.public_key[0], adv.public_key[1]
                                            )
                                        } else {
                                            adv.name.clone()
                                        };
                                        // NODE_DISCOVER_RESP has no name — fill Discover rows from Adverts
                                        // even after the scan window (and for Flood/multi-hop adverts).
                                        let mut discover_name_updated = false;
                                        if !discover_results.is_empty() {
                                            let mut prefix = [0u8; 8];
                                            prefix.copy_from_slice(&adv.public_key[..8]);
                                            if let Some(entry) = discover_results
                                                .iter_mut()
                                                .find(|e| e.pubkey_prefix == prefix)
                                            {
                                                entry.full_pubkey = Some(adv.public_key);
                                                if !adv.name.is_empty()
                                                    && (is_placeholder_node_name(&entry.name)
                                                        || entry.name != adv.name)
                                                {
                                                    entry.name = adv.name.clone();
                                                    discover_name_updated = true;
                                                }
                                            }
                                        }
                                        let now = Instant::now();
                                        let role_u8 = node_role_to_u8(adv.role);
                                        let mut stored = StoredContact {
                                            public_key: adv.public_key,
                                            name: display_name.clone(),
                                            role: role_u8,
                                            favorite: false,
                                            saved: true,
                                            claimed: false,
                                            deleted: false,
                                            rssi_dbm: meta.rssi_dbm,
                                            snr_x10: meta.snr_x10,
                                            hops: pkt.path.len().min(u8::MAX as usize) as u8,
                                            last_seen_ts: (now.as_secs() & 0xFFFF_FFFF) as u32,
                                            location_e6: adv.location_e6,
                                        };
                                        let mut should_persist = false;
                                        // Exact key, or same 8-byte prefix (Discover/Claim prefix rows).
                                        if let Some(existing) = heard_contacts.iter_mut().find(|(c, _, _)| {
                                            !c.deleted
                                                && (c.public_key == adv.public_key
                                                    || c.public_key[..8] == adv.public_key[..8])
                                        }) {
                                            stored.favorite = existing.0.favorite;
                                            stored.claimed = existing.0.claimed;
                                            let key_upgraded = existing.0.public_key != adv.public_key;
                                            // Never replace a real name with empty/Node-XXXX from a bad parse.
                                            if !adv.name.is_empty() {
                                                stored.name = adv.name.clone();
                                            } else if !existing.0.name.is_empty() {
                                                stored.name = existing.0.name.clone();
                                            }
                                            let meta_changed = existing.0.name != stored.name
                                                || existing.0.role != stored.role
                                                || existing.0.location_e6 != stored.location_e6
                                                || key_upgraded;
                                            let stale_save = existing.2.map_or(true, |t| {
                                                t.elapsed() >= Duration::from_secs(600)
                                            });
                                            should_persist = meta_changed || stale_save;
                                            existing.0 = stored.clone();
                                            let mut item = stored_contact_to_item(&stored);
                                            item.last_heard = SharedString::from("just now");
                                            existing.1 = item;
                                            if should_persist {
                                                existing.2 = Some(now);
                                            }
                                        } else if heard_contacts.len() < 128 {
                                            should_persist = true;
                                            let mut item = stored_contact_to_item(&stored);
                                            item.last_heard = SharedString::from("just now");
                                            heard_contacts.push((stored.clone(), item, Some(now)));
                                        }
                                        if should_persist {
                                            let _ = contact_store.upsert(&mut kv, &stored);
                                            if ui.get_save_to_sd() {
                                                if let Some(service) =
                                                    sd.as_mut().filter(|s| s.is_mounted())
                                                {
                                                    let _ = sd_contact_archive
                                                        .append_contact(service, &stored);
                                                }
                                            }
                                        }
                                        sync_contacts_to_ui(
                                            &ui,
                                            &heard_contacts,
                                            contacts_filter,
                                            contacts_sort,
                                            &contacts_search,
                                            &mut contacts_page,
                                        );
                                        if discover_scanning && pkt.path.is_empty() {
                                            let mut prefix = [0u8; 8];
                                            prefix.copy_from_slice(&adv.public_key[..8]);
                                            upsert_discover_entry(
                                                &mut discover_results,
                                                prefix,
                                                Some(adv.public_key),
                                                Some(display_name.clone()),
                                                role_u8,
                                                meta.rssi_dbm,
                                                meta.snr_x10,
                                                None,
                                                now,
                                            );
                                            discover_name_updated = true;
                                        }
                                        if discover_name_updated || (should_persist && stored.claimed)
                                        {
                                            if discover_name_updated {
                                                sync_discover_to_ui(
                                                    &ui,
                                                    &discover_results,
                                                    &heard_contacts,
                                                    discover_repeaters_only,
                                                    discover_scanning,
                                                    discover_countdown,
                                                );
                                            }
                                            if stored.claimed || admin.claims.iter().any(|e| {
                                                e.pubkey == adv.public_key
                                                    || e.pubkey[..8] == adv.public_key[..8]
                                            }) {
                                                admin::sync_claimed_list(
                                                    &ui,
                                                    &heard_contacts,
                                                    &admin.claims,
                                                );
                                            }
                                        }
                                        // A Claim tapped before this advert arrived was
                                        // deferred (prefix only). Now that the full key is
                                        // known, open the password prompt automatically.
                                        if pending_claim_prefix
                                            .is_some_and(|p| p == adv.public_key[..8])
                                        {
                                            pending_claim_prefix = None;
                                            claim_target.set(Some(adv.public_key));
                                            ui.set_device_info_open(false);
                                            passphrase_ui::open(
                                                &ui,
                                                &passphrase,
                                                Purpose::ClaimAdmin,
                                            );
                                            show_toast(
                                                &ui,
                                                "info",
                                                "Claim",
                                                "Node heard — enter its admin password",
                                            );
                                            println!(
                                                "admin: deferred claim resumed for {:02x}{:02x}{:02x}{:02x}…",
                                                adv.public_key[0],
                                                adv.public_key[1],
                                                adv.public_key[2],
                                                adv.public_key[3]
                                            );
                                        }
                                        println!(
                                            "Metis Mesh OS: verified advert from '{}' ({:?})",
                                            display_name, adv.role
                                        );
                                    }
                                    Err(e) => {
                                        println!("Metis Mesh OS: advert rejected ({e:?})");
                                    }
                                }
                            } else if pkt.payload_type == PayloadType::Control {
                                if discover_scanning {
                                    handle_discover_control_rx(
                                        &ui,
                                        &pkt.payload,
                                        discover_scan_tag,
                                        meta.rssi_dbm,
                                        meta.snr_x10,
                                        &mut discover_results,
                                        &heard_contacts,
                                        discover_repeaters_only,
                                        discover_countdown,
                                    );
                                }
                            } else if admin.session.is_some()
                                && matches!(
                                    pkt.payload_type,
                                    PayloadType::Response | PayloadType::Path | PayloadType::TxtMsg
                                )
                            {
                                // Admin correlates replies itself; the shared dedup
                                // cache must not veto a reply whose first copy
                                // arrived before the request was outstanding.
                                admin.on_rx(&ui, &identity, &pkt, &mut heard_contacts);
                                claims_dirty |= apply_admin_outcomes(
                                    &ui,
                                    &identity,
                                    &mut kv,
                                    &mut rng,
                                    &mut admin,
                                    &mut heard_contacts,
                                    &mut contact_store,
                                    &mut sd,
                                    &mut sd_contact_archive,
                                    contacts_filter,
                                    contacts_sort,
                                    &contacts_search,
                                    &mut contacts_page,
                                );
                            } else if is_dup && pkt.payload_type == PayloadType::GrpTxt {
                                // Count repeater echoes of our own outgoing messages (all channels)
                                // and record each heard echo for the sent-bubble RX Heard Log overlay.
                                let h = pkt.dedup_hash();
                                if let Some(&(_, msg_id, conv_id)) =
                                    recent_tx_hashes.iter().rev().find(|&&(hash, _, _)| hash == h)
                                {
                                    let hop_n = pkt.path.len() as i32;
                                    let rpt_label = match pkt.path.last().copied() {
                                        Some(hash_byte) => {
                                            if let Some((c, _, _)) = heard_contacts
                                                .iter()
                                                .find(|(c, _, _)| c.public_key[0] == hash_byte)
                                            {
                                                format!("{} ({}h, {} dBm)", c.name, hop_n, meta.rssi_dbm)
                                            } else {
                                                format!(
                                                    "Repeater #{:02X} ({}h, {} dBm)",
                                                    hash_byte, hop_n, meta.rssi_dbm
                                                )
                                            }
                                        }
                                        None => format!("Direct ({} dBm)", meta.rssi_dbm),
                                    };
                                    let entry = RxHeardEntry {
                                        node_name: SharedString::from(rpt_label.as_str()),
                                        snr: format_snr_x10(meta.snr_x10),
                                        positive: meta.snr_x10 >= 0,
                                    };
                                    {
                                        let mut logs = heard_logs.borrow_mut();
                                        if let Some((_, list)) =
                                            logs.iter_mut().find(|(id, _)| *id == msg_id)
                                        {
                                            if list.len() < 32 {
                                                list.push(entry);
                                            }
                                            if open_heard_msg_id.get() == msg_id {
                                                ui.set_rx_heard_log(ModelRc::new(VecModel::from(
                                                    list.clone(),
                                                )));
                                            }
                                        } else {
                                            if logs.len() >= 32 {
                                                logs.remove(0);
                                            }
                                            let list = alloc::vec![entry];
                                            if open_heard_msg_id.get() == msg_id {
                                                ui.set_rx_heard_log(ModelRc::new(VecModel::from(
                                                    list.clone(),
                                                )));
                                            }
                                            logs.push((msg_id, list));
                                        }
                                    }
                                    if conv_id == 0 {
                                        let mut msgs = public_messages.borrow_mut();
                                        if let Some(m) = msgs.iter_mut().find(|m| m.id == msg_id) {
                                            m.heard_count += 1;
                                            m.hops = m.hops.max(hop_n);
                                            m.status = SharedString::from("heard");
                                            let hc = m.heard_count;
                                            let hp = m.hops;
                                            if ui.get_open_conversation_id() == 0 {
                                                sync_public_messages_to_ui(
                                                    &ui,
                                                    &msgs,
                                                    public_visible_limit.get(),
                                                );
                                            }
                                            println!(
                                                "Metis Mesh OS: #Public TX id={} repeated by '{}' (heard={}, hops={})",
                                                msg_id, rpt_label, hc, hp
                                            );
                                        }
                                    } else {
                                        let mut chs = extra_channels.borrow_mut();
                                        if let Some(ch) = chs.iter_mut().find(|c| c.id == conv_id) {
                                            if let Some(m) = ch.messages.iter_mut().find(|m| m.id == msg_id) {
                                                m.heard_count += 1;
                                                m.hops = m.hops.max(hop_n);
                                                m.status = SharedString::from("heard");
                                                let hc = m.heard_count;
                                                let hp = m.hops;
                                                if ui.get_open_conversation_id() == conv_id {
                                                    sync_public_messages_to_ui(
                                                        &ui,
                                                        &ch.messages,
                                                        DEFAULT_VISIBLE_MESSAGES,
                                                    );
                                                }
                                                println!(
                                                    "Metis Mesh OS: Channel {} TX id={} repeated by '{}' (heard={}, hops={})",
                                                    conv_id, msg_id, rpt_label, hc, hp
                                                );
                                            }
                                        }
                                    }
                                }
                            } else if !is_dup && pkt.payload_type == PayloadType::GrpTxt {
                                match GroupMessage::decrypt(&pkt.payload, &public_secret) {
                                    Ok(grp) => {
                                        if blocked_senders
                                            .borrow()
                                            .iter()
                                            .any(|s| s == &grp.sender)
                                        {
                                            println!(
                                                "Metis Mesh OS: ignoring #Public RX from blocked sender '{}'",
                                                grp.sender
                                            );
                                            continue;
                                        }
                                        if grp.timestamp >= 1_700_000_000
                                            && !matches!(wall_clock, Some((_, _, 2)))
                                        {
                                            let mut sender_key = [0u8; 32];
                                            let sb = grp.sender.as_bytes();
                                            let n = sb.len().min(32);
                                            sender_key[..n].copy_from_slice(&sb[..n]);
                                            if let Some(consensus) = record_peer_clock_vote(
                                                &mut peer_clock_votes,
                                                sender_key,
                                                grp.timestamp,
                                            ) {
                                                wall_clock = Some((consensus, Instant::now(), 1));
                                                rtc_save_wall_clock(&rtc, consensus);
                                                apply_clock_to_ui(&ui, consensus);
                                                println!(
                                                    "Metis Mesh OS: clock synced from mesh consensus (unix={})",
                                                    consensus
                                                );
                                            } else if !matches!(wall_clock, Some((_, _, 1))) {
                                                wall_clock = Some((grp.timestamp, Instant::now(), 0));
                                                apply_clock_to_ui(&ui, grp.timestamp);
                                            }
                                        }
                                        let msg_ts = if grp.timestamp >= 1_700_000_000 {
                                            grp.timestamp
                                        } else if let Some((base_unix, synced_at, _)) = wall_clock {
                                            base_unix.saturating_add(synced_at.elapsed().as_secs() as u32)
                                        } else {
                                            grp.timestamp
                                        };
                                        let time_label = if msg_ts >= 1_700_000_000 {
                                            let tz = parse_tz_offset_secs(ui.get_timezone().as_str());
                                            format_time_hm(msg_ts, tz, ui.get_use_24h())
                                        } else {
                                            alloc::string::String::from("now")
                                        };
                                        let local_name = ui.get_node_name();
                                        let has_mention = !local_name.is_empty()
                                            && contains_mention_ci(&grp.body, local_name.as_str());
                                        let id = next_msg_id.get();
                                        next_msg_id.set(id + 1);
                                        let stored = StoredMessage {
                                            id: id as u32,
                                            conversation_id: 0,
                                            timestamp_s: msg_ts,
                                            outgoing: false,
                                            tx_ok: true,
                                            has_self_mention: has_mention,
                                            hops: pkt.path.len().min(u8::MAX as usize) as u8,
                                            byte_len: grp.body.len().min(u16::MAX as usize) as u16,
                                            rssi_dbm: meta.rssi_dbm,
                                            snr_x10: meta.snr_x10,
                                            sender_name: grp.sender.clone(),
                                            body: grp.body.clone(),
                                            channel_tag: alloc::string::String::from("#Public"),
                                            time_label: time_label.clone(),
                                        };
                                        let _ = msg_store.append(&mut kv, &stored);
                                        if ui.get_save_to_sd() {
                                            if let Some(service) =
                                                sd.as_mut().filter(|s| s.is_mounted())
                                            {
                                                let _ = sd_msg_archive
                                                    .append_message(service, &stored);
                                            }
                                        }
                                                                    let item = stored_message_to_item(&stored, &emoji_registry.borrow(), ui.get_node_name().as_str());
                                        let actively_viewing = !ui.get_locked()
                                            && ui.get_active_app().as_str() == "chat"
                                            && ui.get_open_conversation_id() == 0;
                                        {
                                            let mut msgs = public_messages.borrow_mut();
                                            if msgs.len() >= 64 {
                                                msgs.remove(0);
                                            }
                                            msgs.push(item);
                                            if ui.get_open_conversation_id() == 0 {
                                                sync_public_messages_to_ui(
                                                    &ui,
                                                    &msgs,
                                                    public_visible_limit.get(),
                                                );
                                            }
                                        }
                                        if !actively_viewing {
                                            public_unread.set(public_unread.get() + 1);
                                            if has_mention {
                                                mention_unread.set(mention_unread.get() + 1);
                                                ui.set_unread_mentions(mention_unread.get());
                                            }
                                            ui.set_latest_rx_source(SharedString::from("#Public"));
                                            ui.set_latest_rx_sender(SharedString::from(grp.sender.as_str()));
                                            ui.set_latest_rx_body(SharedString::from(grp.body.as_str()));
                                            ui.set_latest_rx_count(public_unread.get());
                                            ui.set_latest_rx_is_dm(false);
                                        }
                                        refresh_public_conv(
                                            &ui,
                                            &format!("{}: {}", grp.sender, grp.body),
                                            time_label.as_str(),
                                            public_unread.get(),
                                        );
                                        if has_mention {
                                            if !csv_contains_id(ui.get_muted_mentions_csv().as_str(), 0) {
                                                audio::play(Cue::Mention);
                                            }
                                        } else if !csv_contains_id(ui.get_muted_convs_csv().as_str(), 0) {
                                            audio::play(Cue::ChannelMessage);
                                        }
                                        println!(
                                            "Metis Mesh OS: #Public RX from '{}': {}",
                                            grp.sender, grp.body
                                        );
                                    }
                                    Err(e) => {
                                        // Try any user-joined channel whose 1-byte hash matches.
                                        let mut matched = false;
                                        if let Some(&hdr_hash) = pkt.payload.first() {
                                            let mut chs = extra_channels.borrow_mut();
                                            for ch in chs.iter_mut() {
                                                if ch.secret.channel_hash() != hdr_hash {
                                                    continue;
                                                }
                                                if let Ok(grp) = GroupMessage::decrypt(&pkt.payload, &ch.secret) {
                                                    let id = next_msg_id.get();
                                                    next_msg_id.set(id + 1);
                                                    let time_label = if grp.timestamp >= 1_700_000_000 {
                                                        let tz = parse_tz_offset_secs(ui.get_timezone().as_str());
                                                        format_time_hm(grp.timestamp, tz, ui.get_use_24h())
                                                    } else {
                                                        alloc::string::String::from("now")
                                                    };
                                                    let stored = StoredMessage {
                                                        id: id as u32,
                                                        conversation_id: ch.id as u32,
                                                        timestamp_s: grp.timestamp,
                                                        outgoing: false,
                                                        tx_ok: true,
                                                        has_self_mention: false,
                                                        hops: pkt.path.len().min(u8::MAX as usize) as u8,
                                                        byte_len: grp.body.len().min(u16::MAX as usize) as u16,
                                                        rssi_dbm: meta.rssi_dbm,
                                                        snr_x10: meta.snr_x10,
                                                        sender_name: grp.sender.clone(),
                                                        body: grp.body.clone(),
                                                        channel_tag: ch.name.clone(),
                                                        time_label,
                                                    };
                                                    let item = stored_message_to_item(&stored, &emoji_registry.borrow(), ui.get_node_name().as_str());
                                                    if ch.messages.len() >= 64 {
                                                        ch.messages.remove(0);
                                                    }
                                                    ch.messages.push(item);
                                                    let is_open = !ui.get_locked()
                                                        && ui.get_active_app().as_str() == "chat"
                                                        && ui.get_open_conversation_id() == ch.id;
                                                    if is_open {
                                                        sync_public_messages_to_ui(&ui, &ch.messages, DEFAULT_VISIBLE_MESSAGES);
                                                    } else {
                                                        ch.unread = ch.unread.saturating_add(1);
                                                    }
                                                    println!(
                                                        "Metis Mesh OS: {} RX from '{}': {}",
                                                        ch.name, grp.sender, grp.body
                                                    );
                                                    matched = true;
                                                    break;
                                                }
                                            }
                                        }
                                        if matched {
                                            let msgs = public_messages.borrow();
                                            let preview = msgs
                                                .last()
                                                .map(|m| format!("{}: {}", m.sender_name, m.body))
                                                .unwrap_or_else(|| alloc::string::String::from("MeshCore #Public channel"));
                                            let last_time = msgs
                                                .last()
                                                .map(|m| m.timestamp.clone())
                                                .unwrap_or_else(|| SharedString::from(""));
                                            refresh_public_conv(&ui, &preview, last_time.as_str(), public_unread.get());
                                        } else {
                                            println!(
                                                "Metis Mesh OS: GrpTxt not #Public or invalid ({e:?})"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            println!(
                                "Metis Mesh OS: LoRa RX non-MeshCore frame ({} B, RSSI {} dBm, {e:?})",
                                meta.len, meta.rssi_dbm
                            );
                        }
                    }

                    // Per-30-min 24h packet graph for today (drops empty slots; resets at local midnight).
                    // Runs after Packet::decode so any clock sync from this packet is already reflected.
                    packets_heard_total += 1;
                    ui.set_packets_heard(packets_heard_total);
                    if let Some((base_unix, synced_at, _)) = wall_clock {
                        let now_u = base_unix.saturating_add(synced_at.elapsed().as_secs() as u32) as i64;
                        let tz = parse_tz_offset_secs(ui.get_timezone().as_str()) as i64;
                        let local = now_u + tz;
                        let cur_day = local.div_euclid(86_400);
                        let cur_slot = (local.rem_euclid(86_400) / 1_800) as usize;
                        if pkt_day_num.is_some_and(|prev| prev != cur_day) {
                            pkt_slots = [0; 48];
                            packets_heard_total = 1;
                            ui.set_packets_heard(1);
                        }
                        pkt_day_num = Some(cur_day);
                        pkt_slots[cur_slot.min(47)] = pkt_slots[cur_slot.min(47)].saturating_add(1);
                        apply_pkt_graph_to_ui(&ui, &pkt_slots);
                    }
                }
                Ok(None) => {}
                Err(radio::RadioError::CrcError) => {
                    airtime.note_err();
                    println!("Metis Mesh OS: LoRa RX CRC error (discarded)");
                }
                Err(e) => {
                    airtime.note_err();
                    println!("Metis Mesh OS: LoRa RX error ({e:?})");
                }
            }
        }

        // Airtime: close the 1-second utilization bucket and keep the Home KPI
        // fresh. The AIR.MAP screen refreshes through the 1 Hz Market `.mapp`
        // tick while `market_active_app_id == "airtime"`.
        if last_air_tick.elapsed() >= Duration::from_secs(1) {
            last_air_tick = Instant::now();
            airtime.roll_second();
            ui.set_airtime_pct(airtime.avg_pct() as i32);
        }

        // Signal & Traffic: Probe Now sends one Discover probe (replies refresh
        // RSSI/SNR/bars through the normal RX path); Auto-Discover re-probes on
        // the Settings-backed poll interval. Neither fights a running Discover
        // scan — its replies already serve the same purpose.
        if !spec_owns_radio && pending_signal_probe.replace(false) {
            if discover_scanning {
                show_toast(&ui, "info", "Signal Probe", "Discover scan already running");
            } else {
                send_discover_req(
                    &ui,
                    &mut radio,
                    &mut dedup,
                    &mut tx_direct_total,
                    &mut airtime,
                    &mut discover_scan_tag,
                    &discover_results,
                    &heard_contacts,
                    true,
                    discover_countdown,
                    false,
                );
                last_signal_probe = Instant::now();
                show_toast(
                    &ui,
                    "info",
                    "Signal Probe",
                    "Pinging nearby repeaters — watch SNR / RSSI",
                );
            }
        }
        if ui.get_signal_auto_discover() {
            let interval_secs: u64 = match ui.get_signal_poll_interval().as_str() {
                "1 min" => 60,
                "15 min" => 900,
                "30 min" => 1_800,
                _ => 300,
            };
            if !discover_scanning
                && !spec_owns_radio
                && radio.is_some()
                && last_signal_probe.elapsed() >= Duration::from_secs(interval_secs)
            {
                last_signal_probe = Instant::now();
                // Reuse the live tag once one exists so background probes stay
                // toast-quiet (send_discover_req only announces fresh scans).
                let reuse = discover_scan_tag != 0;
                send_discover_req(
                    &ui,
                    &mut radio,
                    &mut dedup,
                    &mut tx_direct_total,
                    &mut airtime,
                    &mut discover_scan_tag,
                    &discover_results,
                    &heard_contacts,
                    true,
                    discover_countdown,
                    reuse,
                );
                println!("Metis Mesh OS: signal auto-probe sent (every {interval_secs}s)");
            }
        } else {
            // Disabled: keep the timer reset so enabling starts a fresh interval.
            last_signal_probe = Instant::now();
        }

        // Claim verify replies arrive in the LoRa RX path above; finish before the next draw.
        claims_dirty |= complete_claim_verify(
            &ui,
            &identity,
            &mut kv,
            &mut rng,
            &mut admin,
            &claim_target,
            &passphrase,
            &mut heard_contacts,
            &mut contact_store,
        );

        // Synthetic focus taps go through dispatch here, outside any Slint callback.
        focus.flush_pointer(ui.window());
        let now_ms = Instant::now().as_millis();
        // Keep the unlock controller in sync with the bridged PIN settings props
        // (covers boot apply, Settings toggles, and PIN setup/clear alike).
        unlock.set_pin_lock(
            &ui,
            ui.get_pin_lock_enabled(),
            ui.get_unlock_pin_hash().as_str(),
            ui.get_unlock_pin_len().max(0) as usize,
        );
        unlock.tick(&ui, now_ms);
        focus.tick(&ui, now_ms);

        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|renderer| {
            frame_buffer.render_and_flush(renderer);
        });

        // Passphrase-protected backup work. It starts one frame after the "Working" state
        // was queued, so the user sees it before the device blocks for the KDF.
        if let Some(op) = passphrase_ui::take_ready(&pending_backup) {
            // The card is only touched when the user has enabled `save_to_sd`.
            let card_enabled = ui.get_save_to_sd();
            let status = match op.purpose() {
                Purpose::ClaimAdmin => {
                    // Validate with AnonReq login before writing the claim table. Keep the
                    // overlay busy until admin.take_claim_outcome() finishes the attempt.
                    let password =
                        alloc::string::String::from_utf8_lossy(op.passphrase()).into_owned();
                    drop(op);
                    if let Some(pk) = claim_target.get() {
                        let wall_unix = wall_clock
                            .map(|(base, at, _)| base.saturating_add(at.elapsed().as_secs() as u32));
                        let mut link = admin::Link {
                            ui: &ui,
                            identity: &identity,
                            radio: &mut radio,
                            dedup: &mut dedup,
                            tx_flood_total: &mut tx_flood_total,
                            airtime: &mut airtime,
                            wall_unix,
                            our_loc: latest_gps_fix.and_then(|f| f.location_e6()),
                        };
                        match admin.start_claim_verify(&mut link, pk, password) {
                            Ok(()) => {
                                // Leave passphrase overlay open ("Checking password…").
                                continue;
                            }
                            Err(e) => {
                                let _ = claim_target.take();
                                passphrase_ui::close(&ui, &passphrase);
                                show_toast(&ui, "error", "Claim failed", e);
                            }
                        }
                    } else {
                        passphrase_ui::close(&ui, &passphrase);
                        show_toast(&ui, "error", "Claim failed", "No claim target");
                    }
                    // Skip finish() — overlay already closed or still verifying.
                    continue;
                }
                Purpose::Export => {
                    let snapshot = read_settings(&ui, backlight_mode().into());
                    let card = if card_enabled { sd.as_mut() } else { None };
                    match backup::export(&mut flash_fs, card, &snapshot, op.passphrase(), &mut rng) {
                        Ok(exported) => {
                            println!(
                                "Metis Mesh OS: settings backup written ({}, card copy {:?})",
                                exported.name, exported.card
                            );
                            exported.summary()
                        }
                        Err(e) => {
                            println!("Metis Mesh OS: settings backup failed ({:?})", e);
                            e.message()
                        }
                    }
                }
                Purpose::Import => {
                    let card = if card_enabled { sd.as_mut() } else { None };
                    match backup::import(&mut flash_fs, card, op.passphrase()) {
                        Ok((name, restored, source)) => {
                            // Apply only after the file has authenticated and decoded.
                            apply_settings(&ui, &restored);
                            set_backlight_mode(restored.kb_backlight.into());
                            saved_brightness.set(restored.brightness);
                            backlight.borrow_mut().set_level(restored.brightness, &delay);
                            println!(
                                "Metis Mesh OS: settings restored from {name} ({})",
                                source.label()
                            );
                            format!("Restored settings from {name} ({}).", source.label())
                        }
                        Err(e) => {
                            println!("Metis Mesh OS: settings restore failed ({:?})", e);
                            e.message()
                        }
                    }
                }
            };
            passphrase_ui::finish(&ui, op, &status);
        }

        // Claim state changed: refresh Contacts, Discover, Admin list and an open Device Info card.
        if core::mem::take(&mut claims_dirty) {
            sync_contacts_to_ui(
                &ui,
                &heard_contacts,
                contacts_filter,
                contacts_sort,
                &contacts_search,
                &mut contacts_page,
            );
            refresh_claim_views(
                &ui,
                &heard_contacts,
                &discover_results,
                &admin.claims,
                device_info_node,
                discover_repeaters_only,
                discover_scanning,
                discover_countdown,
            );
        }

        // Card format: runs after this frame has been drawn, because it blocks for seconds.
        if core::mem::take(&mut format_card_next) {
            match sd.as_mut() {
                Some(service) => {
                    let mut seed = [0u8; 4];
                    rng.read(&mut seed);
                    let result = files::format_card(service, u32::from_le_bytes(seed));
                    ui.set_sd_formatting(false);
                    sd_msg_archive.reset();
                    sd_contact_archive.reset();
                    match result {
                        Ok(()) => {
                            println!("Metis Mesh OS: microSD formatted as FAT32 and mounted");
                            ui.set_sd_card_mounted(true);
                            ui.set_sd_needs_format(false);
                            publish_sd_usage(&ui, Some(&mut *service));
                            show_toast(&ui, "success", "microSD Ready", "Card formatted as FAT32 and mounted.");
                            if files::split(&current_files_path).map(|(v, _)| v) == Some(files::Volume::Card) {
                                // The new card is empty, so show the root without re-reading it.
                                current_files_path = alloc::string::String::from("/sd");
                                current_listing.clear();
                                ui.set_sd_current_path(SharedString::from(current_files_path.as_str()));
                                ui.set_sd_entries(ModelRc::new(VecModel::from(alloc::vec::Vec::<SdEntry>::new())));
                            }
                        }
                        Err(msg) => {
                            println!("Metis Mesh OS: microSD format failed ({msg})");
                            let mounted = service.is_mounted();
                            ui.set_sd_card_mounted(mounted);
                            ui.set_sd_needs_format(!mounted);
                            publish_sd_usage(&ui, if mounted { Some(&mut *service) } else { None });
                            show_toast(&ui, "error", "Format Failed", &msg);
                        }
                    }
                }
                None => {
                    ui.set_sd_formatting(false);
                    show_toast(&ui, "error", "Format Failed", "No microSD card inserted.");
                }
            }
        }

        // Internal storage format: user-confirmed in the Files app, erases /flash only.
        if core::mem::take(&mut format_flash_next) {
            let result = files::format_flash(&mut flash_fs);
            ui.set_flash_formatting(false);
            match result {
                Ok(()) => {
                    // The marker tells the next boot that this volume is a formatted one, so a
                    // later failure to mount is reported instead of silently reformatted.
                    storage::set_fs_marker(&mut kv);
                    ui.set_flash_unavailable(false);
                    println!("Metis Mesh OS: internal storage formatted (user request)");
                    if files::split(&current_files_path).map(|(v, _)| v) == Some(files::Volume::Flash) {
                        // The volume is empty now, so show its root without re-reading it.
                        current_files_path = alloc::string::String::from("/flash");
                        current_listing.clear();
                        ui.set_sd_current_path(SharedString::from(current_files_path.as_str()));
                        ui.set_sd_entries(ModelRc::new(VecModel::from(alloc::vec::Vec::<SdEntry>::new())));
                    }
                    publish_flash_usage(&ui, &mut flash_fs);
                    show_toast(
                        &ui,
                        "success",
                        "Internal Storage Ready",
                        "Formatted. Battery history and backups start fresh.",
                    );
                }
                Err(msg) => {
                    println!("Metis Mesh OS: internal storage format failed ({msg})");
                    publish_flash_usage(&ui, &mut flash_fs);
                    show_toast(&ui, "error", "Format Failed", &msg);
                }
            }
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

/// Restarts the device. `esp_hal::system::software_reset` returns `()` in esp-hal 0.23, so the
/// spin loop makes the diverging type explicit for the callers.
fn restart() -> ! {
    esp_hal::system::software_reset()
}

fn populate_app_shortcuts(
    ui: &MetisMeshWindow,
    pinned_ids: &[alloc::string::String],
) -> Rc<RefCell<alloc::vec::Vec<AppShortcut>>> {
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
        AppShortcut { id: "admin".into(), label: "Admin".into(), glyph: "#".into(), accent: rgb(0xFACC15), badge: 0, pinned: is_pinned("admin") },
        // Advertise / Discover / Terminal / Airtime are seeded `.mapp` apps
        // (`ADV.MAP` / `DISC.MAP` / `TERM.MAP` / `AIR.MAP`); sync_drawer_apps
        // merges them from `/flash/APPS/`.
        AppShortcut { id: "files".into(), label: "SD Files".into(), glyph: "▤".into(), accent: rgb(0xFBBF24), badge: 0, pinned: is_pinned("files") },
        AppShortcut { id: "market".into(), label: "Market".into(), glyph: "⊞".into(), accent: rgb(0x38BDF8), badge: 0, pinned: is_pinned("market") },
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

    all
}

/// Holds the 9 built-in full-color emojis (flash is nearly full; each embedded
/// glyph costs ~1.7 KB) plus an optional WADAMESH `emoji.pack` loaded from microSD
/// into the T-Deck's 8 MB PSRAM, which provides the full Twemoji set.
struct EmojiRegistry {
    builtins: alloc::vec::Vec<(u32, metis_mesh_ui::EmojiPickerEntry)>,
    pack: Option<metis_mesh_core::emoji_pack::EmojiPack>,
}

impl EmojiRegistry {
    fn from_ui(ui: &MetisMeshWindow) -> Self {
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
        }
    }

    fn has_pack(&self) -> bool {
        self.pack.is_some()
    }

    fn set_pack(&mut self, pack: metis_mesh_core::emoji_pack::EmojiPack) {
        self.pack = Some(pack);
    }

    fn lookup_image(&self, key: u32) -> Option<slint::Image> {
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
    /// preserves a visible `[emoji]` marker instead of rendering a blank bubble.
    fn resolve_text(
        &self,
        input: &str,
        fallback_on_missing: bool,
    ) -> (alloc::string::String, ModelRc<slint::Image>) {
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
        let mut text = split.text;
        if fallback_on_missing && text.is_empty() && imgs.is_empty() && missing > 0 {
            text.push_str("[emoji]");
        }
        (text, ModelRc::new(VecModel::from(imgs)))
    }

    /// Converts `input` into ordered inline [`metis_mesh_ui::ComposerRun`]s so text and
    /// full-color emojis render strictly inline in exact typing order.
    fn to_composer_runs(&self, input: &str) -> alloc::vec::Vec<metis_mesh_ui::ComposerRun> {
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
    fn picker_entries(&self, cat: i32) -> alloc::vec::Vec<metis_mesh_ui::EmojiPickerEntry> {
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

/// Records a peer's advertised/message timestamp and returns a consensus Unix time once
/// at least 2 distinct peers agree within +/-5 minutes, preventing a single misconfigured
/// repeater from poisoning the local clock.
fn record_peer_clock_vote(
    votes: &mut alloc::vec::Vec<([u8; 32], u32, Instant)>,
    peer_key: [u8; 32],
    ts: u32,
) -> Option<u32> {
    let now = Instant::now();
    if let Some(existing) = votes.iter_mut().find(|(k, _, _)| *k == peer_key) {
        existing.1 = ts;
        existing.2 = now;
    } else {
        if votes.len() >= 8 {
            votes.remove(0);
        }
        votes.push((peer_key, ts, now));
    }
    // Check if the newest vote agrees with at least 1 other distinct peer within 300 seconds.
    let mut agree_count = 0usize;
    for &(k, v_ts, v_at) in votes.iter() {
        if k == peer_key {
            continue;
        }
        let proj = v_ts.saturating_add(v_at.elapsed().as_secs() as u32);
        if proj.abs_diff(ts) <= 300 {
            agree_count += 1;
        }
    }
    if agree_count >= 1 {
        Some(ts)
    } else {
        None
    }
}

const RTC_CLOCK_MAGIC: u32 = 0x4D54_434B; // "MTCK"

#[esp_hal::ram(unstable(rtc_fast))]
static mut RTC_CLOCK_STATE: (u32, u32, u64) = (0, 0, 0);

fn rtc_save_wall_clock(rtc: &esp_hal::rtc_cntl::Rtc<'_>, unix_secs: u32) {
    let now_us = rtc.time_since_power_up().as_micros();
    unsafe {
        RTC_CLOCK_STATE = (RTC_CLOCK_MAGIC, unix_secs, now_us);
    }
}

fn rtc_load_wall_clock(rtc: &esp_hal::rtc_cntl::Rtc<'_>) -> Option<u32> {
    let (magic, base_unix, base_us) = unsafe { RTC_CLOCK_STATE };
    if magic != RTC_CLOCK_MAGIC || base_unix < 1_700_000_000 {
        return None;
    }
    let now_us = rtc.time_since_power_up().as_micros();
    let elapsed_s = now_us.saturating_sub(base_us) / 1_000_000;
    base_unix.checked_add(elapsed_s as u32)
}

/// Settle time after USB is removed before the cell voltage may be calibrated.
const CAL_SETTLE_SECS: u64 = metis_mesh_core::battery::CAL_SETTLE_SECS;

/// Reads the user's saved "100% full" calibration (mV) from the UI. `0` = uncalibrated.
fn battery_full_mv(ui: &MetisMeshWindow) -> u32 {
    ui.get_battery_full_mv().max(0) as u32
}

/// Wraps a `'static` DMA descriptor or buffer slice for esp-hal's DMA buffer constructors.
/// The macro-allocated statics are already aligned, so this only validates the placement.
fn aligned_dma<T: ?Sized>(buf: &'static mut T) -> esp_hal::dma::aligned::DmaAlignedMut<'static, T> {
    esp_hal::dma::aligned::DmaAlignedMut::new(buf).expect("DMA buffer misaligned or outside DMA memory")
}

/// Spawns an Embassy task, logging instead of panicking when its task pool is exhausted.
fn spawn_logged<S>(
    spawner: &Spawner,
    token: Result<embassy_executor::SpawnToken<S>, embassy_executor::SpawnError>,
    name: &str,
) {
    match token {
        Ok(token) => spawner.spawn(token),
        Err(e) => println!("Metis Mesh OS: {name} task spawn failed ({e:?})"),
    }
}

/// Highest TX power the SX1262 front end is rated for, reported to the companion app.
const MAX_TX_DBM: u8 = 22;

/// Number of bonded phones in an encoded bond table. A malformed table counts as zero, so the
/// UI never shows a stale count when the stored blob cannot be decoded.
fn bond_count(blob: &[u8]) -> i32 {
    match bonds::decode_stored(blob) {
        Ok(records) => i32::try_from(records.len()).unwrap_or(i32::MAX),
        Err(e) => {
            println!("Metis Mesh OS: bond table unreadable ({e:?}), showing 0");
            0
        }
    }
}

/// Parses the Settings Bluetooth PIN (exactly six digits). Anything else falls back to the
/// default so the pairing passkey is always a valid 6-digit number.
fn parse_bt_pin(raw: &str) -> u32 {
    let trimmed = raw.trim();
    if trimmed.len() == 6 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        trimmed.parse().unwrap_or(wireless::DEFAULT_BT_PIN)
    } else {
        wireless::DEFAULT_BT_PIN
    }
}

/// Builds the channel list the companion app sees: slot 0 is Public, followed by saved channels.
fn companion_channels(
    public: &ChannelSecret,
    extra: &[(&str, [u8; 16])],
) -> alloc::vec::Vec<ChannelSlot> {
    let mut out = alloc::vec::Vec::with_capacity(extra.len() + 1);
    out.push(ChannelSlot {
        name: alloc::string::String::from("Public"),
        secret: public.0,
    });
    for (name, secret) in extra {
        out.push(ChannelSlot {
            name: alloc::string::String::from(*name),
            secret: *secret,
        });
    }
    out
}

/// Pushes the node state the MeshCore companion app reads (identity, radio, battery, channels).
/// Latitude/longitude stay zero until position sharing is wired, so the app never sees a fake
/// location; storage totals are reported as zero (unknown) for now.
fn send_companion_snapshot(
    node_name: &str,
    identity: &NodeIdentity,
    radio: &RadioConfig,
    battery_mv: u32,
    channels: alloc::vec::Vec<ChannelSlot>,
) {
    wireless::send_cmd(wireless::WirelessCmd::SetCompanionInfo(alloc::boxed::Box::new(
        CompanionSnapshot {
            node_name: alloc::string::String::from(node_name),
            public_key: identity.public_key_bytes(),
            latitude_e6: 0,
            longitude_e6: 0,
            tx_power_dbm: radio.tx_dbm.clamp(0, 127) as u8,
            max_tx_power_dbm: MAX_TX_DBM,
            // Wire units: frequency in kHz * 1000 / bandwidth in Hz (see companion.rs docs).
            radio_frequency_khz: radio.freq_hz / 1000,
            radio_bandwidth_khz: radio.bw_hz,
            radio_spreading_factor: radio.sf,
            radio_coding_rate: radio.cr,
            battery_mv: u16::try_from(battery_mv).unwrap_or(u16::MAX),
            storage_used_kb: 0,
            storage_total_kb: 0,
            max_contacts: 0,
            channels,
        },
    )));
}

/// Publishes the resting voltage and calibration readiness to the Settings card.
///
/// Calibration is only allowed once USB has been unplugged for `CAL_SETTLE_SECS`, so the
/// stored reference is the true resting cell voltage rather than the charger-boosted one.
fn publish_calibration(ui: &MetisMeshWindow, raw_mv: u32, charging: bool, settled_secs: u64) {
    let full_mv = battery_full_mv(ui);
    let ready = !charging && settled_secs >= CAL_SETTLE_SECS;

    ui.set_battery_resting_mv(raw_mv as i32);
    ui.set_battery_cal_ready(ready);
    ui.set_battery_cal_status(SharedString::from(if full_mv > 0 {
        format!("{}.{:02} V", full_mv / 1000, (full_mv % 1000) / 10)
    } else {
        alloc::string::String::from("Not set")
    }));

    let hint = if charging {
        format!("Unplug USB, then wait {} min", CAL_SETTLE_SECS / 60)
    } else if !ready {
        format!("Settling, ready in {}s", CAL_SETTLE_SECS - settled_secs)
    } else {
        alloc::string::String::from("Ready: tap to save as 100%")
    };
    ui.set_battery_cal_hint(SharedString::from(hint));
}

fn read_battery_adc_mv(
    adc: &mut Adc<'static, esp_hal::peripherals::ADC1<'static>, esp_hal::Blocking>,
    pin: &mut esp_hal::analog::adc::AdcPin<
        esp_hal::peripherals::GPIO4<'static>,
        esp_hal::peripherals::ADC1<'static>,
        AdcCalCurve<esp_hal::peripherals::ADC1<'static>>,
    >,
) -> Option<u32> {
    // 8-sample trimmed mean (drop min and max) to reject SPI/LoRa switching spikes.
    let mut sum: u32 = 0;
    let mut min_v: u32 = u32::MAX;
    let mut max_v: u32 = 0;
    let mut count: u32 = 0;
    for _ in 0..8 {
        if let Ok(mv) = nb::block!(adc.read_oneshot(pin)) {
            let v = u32::from(mv);
            sum += v;
            if v < min_v { min_v = v; }
            if v > max_v { max_v = v; }
            count += 1;
        }
    }
    if count >= 3 {
        Some((sum - min_v - max_v) / (count - 2))
    } else if count > 0 {
        Some(sum / count)
    } else {
        None
    }
}

fn sync_public_messages_to_ui(
    ui: &MetisMeshWindow,
    msgs: &[MessageItem],
    visible_limit: usize,
) {
    let total = msgs.len();
    let start = total.saturating_sub(visible_limit);
    ui.set_has_older_messages(start > 0);
    let mut window = msgs[start..].to_vec();
    // Stamp invite-chip membership fresh at display time: the channels model is
    // the source of truth, so chips can never go stale as the user joins channels.
    if window.iter().any(|m| !m.channel_share.is_empty()) {
        use slint::Model;
        let model = ui.get_channels();
        let mut keys = alloc::vec::Vec::with_capacity(model.row_count());
        for i in 0..model.row_count() {
            if let Some(item) = model.row_data(i) {
                keys.push(channel_name_key(item.title.as_str()));
            }
        }
        for item in window.iter_mut() {
            if !item.channel_share.is_empty() {
                item.channel_joined =
                    keys.contains(&channel_name_key(item.channel_share.as_str()));
            }
        }
    }
    // Same fresh stamp for contact chips: key shares match a saved contact by
    // node-id (first 4 key bytes, see `StoredContact::node_id`), name-only
    // shares by name. Only ever sets `true` — the contacts model may be
    // filtered, and the save handler re-stamps the tapped message itself.
    if window
        .iter()
        .any(|m| !m.contact_share.is_empty() || !m.contact_share_key.is_empty())
    {
        use slint::Model;
        let model = ui.get_contacts();
        let mut node_ids = alloc::vec::Vec::with_capacity(model.row_count());
        let mut names = alloc::vec::Vec::with_capacity(model.row_count());
        for i in 0..model.row_count() {
            if let Some(c) = model.row_data(i) {
                node_ids.push(c.node_id);
                names.push(alloc::string::String::from(c.name.as_str()));
            }
        }
        for item in window.iter_mut() {
            if item.contact_saved {
                continue;
            }
            if !item.contact_share_key.is_empty() {
                let pk = parse_or_derive_pubkey(item.contact_share_key.as_str(), "");
                item.contact_saved =
                    node_ids.contains(&i32::from_le_bytes([pk[0], pk[1], pk[2], pk[3]]));
            } else if !item.contact_share.is_empty() {
                item.contact_saved = names
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(item.contact_share.as_str()));
            }
        }
    }
    ui.set_messages(ModelRc::new(VecModel::from(window)));
}

fn apply_clock_to_ui(ui: &MetisMeshWindow, now_unix: u32) {
    let tz = parse_tz_offset_secs(ui.get_timezone().as_str());
    let use_24h = ui.get_use_24h();
    let t_full = format_time_hm(now_unix, tz, use_24h);
    let (t_hm, t_ampm) = if use_24h {
        (t_full.as_str(), "")
    } else if let Some((hm, ap)) = t_full.rsplit_once(' ') {
        (hm, ap)
    } else {
        (t_full.as_str(), "")
    };
    let d_str = format_date_long(now_unix, tz);
    ui.set_time_str(SharedString::from(t_hm));
    ui.set_ampm_str(SharedString::from(t_ampm));
    ui.set_date_str(SharedString::from(d_str.as_str()));
}

/// Formats a 30-minute slot index (`0..=47`) for lock-screen graph labels.
fn format_pkt_slot_label(slot: usize, use_24h: bool) -> SharedString {
    let slot = slot % 48;
    let hour = slot / 2;
    let half = slot % 2 != 0;
    if use_24h {
        if half {
            SharedString::from(format!("{hour}:30").as_str())
        } else {
            SharedString::from(format!("{hour}h").as_str())
        }
    } else {
        let (h12, suffix) = match hour {
            0 => (12, 'a'),
            1..=11 => (hour, 'a'),
            12 => (12, 'p'),
            h => (h - 12, 'p'),
        };
        if half {
            SharedString::from(format!("{h12}:30{suffix}").as_str())
        } else {
            SharedString::from(format!("{h12}{suffix}").as_str())
        }
    }
}

/// Build the lock-screen packet line graph from 30-min slots with >0 packets.
/// Empty slots are omitted so data never piles into arbitrary fixed buckets.
fn apply_pkt_graph_to_ui(ui: &MetisMeshWindow, pkt_slots: &[u32; 48]) {
    let mut active: alloc::vec::Vec<(usize, u32)> = alloc::vec::Vec::new();
    for (slot, &count) in pkt_slots.iter().enumerate() {
        if count > 0 {
            active.push((slot, count));
        }
    }
    if active.is_empty() {
        ui.set_pkt_graph_img(slint::Image::default());
        ui.set_pkt_points(ModelRc::new(VecModel::default()));
        return;
    }

    let use_24h = ui.get_use_24h();
    let n = active.len();
    if n == 1 {
        let (slot, _) = active[0];
        let pt = PktGraphPoint {
            x_px: 122.0,
            y_px: 10.0,
            label: format_pkt_slot_label(slot, use_24h),
            is_latest: true,
        };
        ui.set_pkt_graph_img(slint::Image::default());
        ui.set_pkt_points(ModelRc::new(VecModel::from(alloc::vec![pt])));
        return;
    }

    let max_c = active.iter().map(|&(_, c)| c).max().unwrap_or(1).max(1);
    let min_c = active.iter().map(|&(_, c)| c).min().unwrap_or(0);
    let x_start: f32 = 14.0;
    let x_end: f32 = 230.0;
    let step = (x_end - x_start) / (n - 1) as f32;
    let label_stride = ((n + 6) / 7).max(1);

    let mut path = alloc::string::String::with_capacity(n * 16);
    let mut points: alloc::vec::Vec<PktGraphPoint> = alloc::vec::Vec::with_capacity(n);
    let mut last_labeled_x: f32 = -100.0;

    for (i, &(slot, c)) in active.iter().enumerate() {
        let x = x_start + step * i as f32;
        let y = if max_c == min_c {
            10.0
        } else {
            23.0 - (c as f32 / max_c as f32) * 19.0
        };
        if i == 0 {
            let _ = core::fmt::write(&mut path, format_args!("M {x:.1} {y:.1}"));
        } else {
            let _ = core::fmt::write(&mut path, format_args!(" L {x:.1} {y:.1}"));
        }
        let is_latest = i + 1 == n;
        let want_label = is_latest || (i % label_stride == 0);
        let label = if want_label && (x - last_labeled_x >= 28.0 || i == 0) {
            last_labeled_x = x;
            format_pkt_slot_label(slot, use_24h)
        } else {
            SharedString::new()
        };
        points.push(PktGraphPoint {
            x_px: x,
            y_px: y,
            label,
            is_latest,
        });
    }

    ui.set_pkt_graph_img(metis_mesh_ui::graph_img::render_polyline_image(
        path.as_str(),
        244,
        28,
        metis_mesh_ui::graph_img::ACCENT_CYAN,
        28,
    ));
    ui.set_pkt_points(ModelRc::new(VecModel::from(points)));
}

/// Formats `AirtimeTracker` into host-widget strings for `AIR.MAP`
/// (264×44 polyline, 0–25% Y scale — matches Market `LineGraph`).
/// Average/peak over the rolling window, budget = 100 − avg, split by
/// cumulative TX/RX airtime, high-load at avg ≥ 10 %.
#[inline(never)]
fn format_airtime_telemetry(t: &radio::AirtimeTracker) -> (
    bool,
    bool,
    alloc::string::String,
    alloc::string::String,
    alloc::string::String,
    alloc::string::String,
    alloc::string::String,
    alloc::string::String,
    alloc::string::String,
    alloc::string::String,
    alloc::string::String,
    alloc::string::String,
    alloc::string::String,
) {
    use core::fmt::Write as _;
    let samples = t.samples();
    let avg = t.avg_pct();
    let tx_s = t.tx_secs();
    let rx_s = t.rx_secs();
    let total_s = (tx_s + rx_s).max(0.1);
    let rx_split = ((((rx_s / total_s) * 100.0) + 0.5) as i32).clamp(0, 100);
    let tx_split = 100 - rx_split;
    let errs = t.err_pkts();
    let high_load = avg >= 10.0;

    let mut path = alloc::string::String::new();
    if samples.is_empty() {
        let _ = write!(path, "M 0 44 L 264 44");
    } else {
        let n = samples.len().max(2);
        for (i, &pct) in samples.iter().enumerate() {
            let x = (i as f32) * (264.0 / (n - 1) as f32);
            let y = 44.0 - (pct.clamp(0.0, 25.0) / 25.0) * 44.0;
            let cmd = if i == 0 { 'M' } else { 'L' };
            let _ = write!(path, "{cmd} {x:.1} {y:.1} ");
        }
    }

    (
        high_load,
        errs > 0,
        format!("{avg:.1}%"),
        format!("{:.1}%", t.peak_pct()),
        format!("{tx_s:.1} s"),
        format!("{rx_s:.0} s"),
        format!("{:.1}%", (100.0 - avg).clamp(0.0, 100.0)),
        format!("{} pkt", t.tx_pkts()),
        format!("{} pkt", t.rx_pkts()),
        format!("{errs}"),
        alloc::string::String::from(if high_load { "Busy" } else { "Healthy" }),
        format!("RX {rx_split}% · TX {tx_split}%"),
        path,
    )
}

fn contains_mention_ci(body: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let body_low = body.to_ascii_lowercase();
    let name_low = name.to_ascii_lowercase();
    let plain = format!("@{name_low}");
    let bracketed = format!("@[{name_low}]");
    body_low.contains(&plain) || body_low.contains(&bracketed)
}

fn rgb_color_u32(rgb: u32) -> Color {
    Color::from_rgb_u8(
        ((rgb >> 16) & 0xFF) as u8,
        ((rgb >> 8) & 0xFF) as u8,
        (rgb & 0xFF) as u8,
    )
}

fn format_snr_x10(snr_x10: i16) -> SharedString {
    let whole = snr_x10 / 10;
    let frac = (snr_x10 % 10).abs();
    let sign = if snr_x10 >= 0 { "+" } else { "" };
    SharedString::from(format!("{sign}{whole}.{frac} dB").as_str())
}

fn node_role_to_u8(role: NodeRole) -> u8 {
    match role {
        NodeRole::Repeater => 1,
        NodeRole::RoomServer => 2,
        _ => 0,
    }
}

fn contact_role_to_node_role(role: u8) -> NodeRole {
    match role {
        1 => NodeRole::Repeater,
        2 => NodeRole::RoomServer,
        _ => NodeRole::Chat,
    }
}

/// FNV-1a key for channel-name membership checks: case-insensitive and indifferent
/// to a leading '#', so `socal`, `#socal`, and `#SoCal` all key the same. Lets
/// invite chips test membership against a compact `&[u64]` with zero allocation
/// (this runs on the RX path, so no per-message `Vec<String>` building).
fn channel_name_key(name: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.trim_start_matches('#').bytes() {
        hash ^= u64::from(b.to_ascii_lowercase());
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn stored_message_to_item(
    m: &StoredMessage,
    emojis: &EmojiRegistry,
    local_node_name: &str,
) -> MessageItem {
    let parsed = metis_mesh_core::parser::parse_message(&m.body, local_node_name);
    let (body_without_mention, mention_before_body) = if let Some(ref pill) = parsed.mention_pill {
        let trimmed = m.body.trim_start();
        let name = pill.trim_start_matches('@');
        let bracketed = format!("@[{name}]");
        let before = trimmed.starts_with(&bracketed) || trimmed.starts_with(pill.as_str());
        let stripped = if m.body.contains(&bracketed) {
            m.body.replacen(&bracketed, "", 1)
        } else if m.body.contains(pill.as_str()) {
            m.body.replacen(pill.as_str(), "", 1)
        } else {
            m.body.clone()
        };
        (alloc::string::String::from(stripped.trim()), before)
    } else {
        (m.body.clone(), false)
    };
    let (display_text, emoji_images) = emojis.resolve_text(&body_without_mention, true);
    // Resolve emoji-only / emoji-prefixed sender names through emoji.pack so the bubble
    // header can render full-color glyphs (Slint software fonts cannot draw emoji codepoints).
    let (sender_display, sender_emoji_images) = emojis.resolve_text(&m.sender_name, false);
    let sender_name_ui = {
        use slint::Model;
        if !sender_display.is_empty() {
            SharedString::from(sender_display.as_str())
        } else if sender_emoji_images.row_count() == 0 {
            // Pack missing / unresolved: keep the raw name rather than blanking the header.
            SharedString::from(m.sender_name.as_str())
        } else {
            SharedString::new()
        }
    };
    let contact_share = parsed.shared_contact_name.unwrap_or_default();
    let contact_share_key = parsed.shared_contact_pubkey.unwrap_or_default();
    let channel_share = parsed.shared_channel_name.unwrap_or_default();
    let channel_share_secret = parsed.shared_channel_secret.unwrap_or_default();
    // `channel_joined` is stamped fresh at display time by
    // `sync_public_messages_to_ui` (membership lives in the channels model).
    let (gps_label, gps_lat, gps_lon) = match parsed.gps_coords {
        Some((lat, lon)) => (
            format!("{:.4}, {:.4}", lat, lon),
            lat as f32,
            lon as f32,
        ),
        None => (alloc::string::String::new(), 0.0, 0.0),
    };
    let status = if m.outgoing {
        if m.tx_ok { "sent" } else { "failed" }
    } else {
        "rx"
    };
    let snr = if m.outgoing {
        SharedString::new()
    } else {
        format_snr_x10(m.snr_x10)
    };
    let ts_label = if m.time_label.is_empty() {
        "saved"
    } else {
        m.time_label.as_str()
    };
    MessageItem {
        id: m.id as i32,
        sender_name: sender_name_ui,
        avatar: SharedString::from(avatar_glyph(&m.sender_name).as_str()),
        accent: rgb_color_u32(accent_rgb_for_name(&m.sender_name)),
        body: SharedString::from(display_text.as_str()),
        emoji_images,
        sender_emoji_images,
        timestamp: SharedString::from(ts_label),
        status: SharedString::from(status),
        hops: i32::from(m.hops),
        heard_count: if m.outgoing { 0 } else { 1 },
        byte_len: i32::from(m.byte_len),
        rssi: i32::from(m.rssi_dbm),
        snr,
        outgoing: m.outgoing,
        has_self_mention: m.has_self_mention || parsed.has_self_mention,
        mention_pill: SharedString::from(parsed.mention_pill.as_deref().unwrap_or("")),
        mention_before_body,
        channel_tag: SharedString::from(m.channel_tag.as_str()),
        contact_share: SharedString::from(contact_share.as_str()),
        contact_share_key: SharedString::from(contact_share_key.as_str()),
        // `contact_saved` is stamped fresh at display time by
        // `sync_public_messages_to_ui` (the contacts model is the truth).
        contact_saved: false,
        channel_share: SharedString::from(channel_share.as_str()),
        channel_share_secret: SharedString::from(channel_share_secret.as_str()),
        channel_joined: false,
        gps_label: SharedString::from(gps_label.as_str()),
        gps_lat,
        gps_lon,
        reaction: SharedString::new(),
    }
}

/// Drains Device Info + Admin callbacks outside the async main future (Xtensa L32R hygiene).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn pump_device_info_and_admin(
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    kv: &mut InternalFlash,
    rng: &mut Rng,
    radio: &mut Option<Sx1262Radio>,
    dedup: &mut DedupCache<64>,
    tx_flood_total: &mut i32,
    airtime: &mut radio::AirtimeTracker,
    wall_clock: Option<(u32, Instant, u8)>,
    our_loc: Option<(i32, i32)>,
    admin: &mut admin::AdminState,
    admin_events: &admin::AdminEvents,
    pending_info_open: &Cell<Option<i32>>,
    pending_info_action: &Cell<Option<InfoAction>>,
    claim_target: &Cell<Option<[u8; 32]>>,
    passphrase: &EntrySlot,
    device_info_node: &mut Option<i32>,
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    discover_results: &[DiscoverEntry],
    contact_store: &mut ContactStore,
    sd: &mut Option<sd::SdService>,
    sd_contact_archive: &mut history::SdAppendCursor,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
    discover_repeaters_only: bool,
    discover_scanning: bool,
    discover_countdown: i32,
    admin_was_open: &mut bool,
    pending_claim_prefix: &mut Option<[u8; 8]>,
    terminal_events: &TerminalEvents,
    terminal_state: &mut TerminalState,
) -> bool {
    let mut claims_dirty = false;
    if let Some(id) = pending_info_open.take() {
        let from_discover = ui.get_active_app().as_str() == "market"
            && ui.get_market_active_app_id().as_str() == "discover";
        if fill_device_info(ui, heard_contacts, discover_results, id, from_discover) {
            *device_info_node = Some(id);
            ui.set_device_info_open(true);
        } else {
            show_toast(ui, "warn", "Device Info", "Node is no longer available");
        }
    }
    let mut info_add_fav: Option<bool> = None;
    let info_id = *device_info_node;
    if let (Some(action), Some(id)) = (pending_info_action.take(), info_id) {
        match action {
            InfoAction::Add => info_add_fav = Some(false),
            InfoAction::Favorite => info_add_fav = Some(true),
            InfoAction::Claim => {
                if let Some((pk, needs_add)) =
                    begin_claim(ui, heard_contacts, discover_results, id, pending_claim_prefix)
                {
                    if needs_add {
                        info_add_fav = Some(false);
                    }
                    claim_target.set(Some(pk));
                    *device_info_node = None;
                    ui.set_device_info_open(false);
                    passphrase_ui::open(ui, passphrase, Purpose::ClaimAdmin);
                }
            }
            InfoAction::Unclaim => {
                let pk = heard_contacts
                    .iter()
                    .find(|(_, i, _)| i.node_id == id)
                    .map(|(c, _, _)| c.public_key);
                if let Some(pk) = pk {
                    match set_claim_state(
                        admin, ui, identity, kv, rng, heard_contacts, contact_store, &pk, None,
                    ) {
                        Ok(name) => show_toast(ui, "info", "Unclaimed", &name),
                        Err(e) => show_toast(ui, "error", "Unclaim failed", e),
                    }
                    claims_dirty = true;
                }
            }
        }
    }
    if let (Some(fav), Some(id)) = (info_add_fav, info_id) {
        handle_discover_add_or_fav(
            ui,
            id,
            fav,
            discover_results,
            heard_contacts,
            contact_store,
            kv,
            sd,
            sd_contact_archive,
            contacts_filter,
            contacts_sort,
            contacts_search,
            contacts_page,
            discover_repeaters_only,
            discover_scanning,
            discover_countdown,
        );
        claims_dirty = true;
    }

    if admin_events.forget.take() {
        if let Some(pk) = admin.take_selected(ui) {
            match set_claim_state(
                admin, ui, identity, kv, rng, heard_contacts, contact_store, &pk, None,
            ) {
                Ok(_) => show_toast(ui, "info", "Admin", "Password forgotten, node unclaimed"),
                Err(e) => show_toast(ui, "error", "Admin", e),
            }
            ui.set_admin_screen(0);
            claims_dirty = true;
        }
    }
    admin_pump(
        ui,
        identity,
        radio,
        dedup,
        tx_flood_total,
        airtime,
        wall_clock,
        our_loc,
        admin,
        admin_events,
        heard_contacts,
        terminal_events,
        terminal_state,
    );
    claims_dirty |= apply_admin_outcomes(
        ui,
        identity,
        kv,
        rng,
        admin,
        heard_contacts,
        contact_store,
        sd,
        sd_contact_archive,
        contacts_filter,
        contacts_sort,
        contacts_search,
        contacts_page,
    );
    // Timeouts finish here; LoRa replies are finished in the main loop after RX.
    claims_dirty |= complete_claim_verify(
        ui, identity, kv, rng, admin, claim_target, passphrase, heard_contacts, contact_store,
    );
    let admin_open_now = ui.get_active_app().as_str() == "admin";
    if admin_open_now && !*admin_was_open {
        ui.set_admin_screen(0);
        admin::sync_claimed_list(ui, heard_contacts, &admin.claims);
    }
    *admin_was_open = admin_open_now;
    claims_dirty
}

/// Manual "Add contact" from the Contacts app (name and/or key; persisted to flash + optional SD).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn add_manual_contact(
    ui: &MetisMeshWindow,
    raw_name: alloc::string::String,
    raw_key: &str,
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    heard_nodes: &mut alloc::vec::Vec<([u8; 32], NodeRole)>,
    contact_store: &mut ContactStore,
    kv: &mut InternalFlash,
    sd: &mut Option<sd::SdService>,
    sd_contact_archive: &mut history::SdAppendCursor,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
) {
    let pk = parse_or_derive_pubkey(raw_key, &raw_name);
    let display_name = if raw_name.is_empty() {
        format!("Node-{:02X}{:02X}", pk[0], pk[1])
    } else {
        raw_name
    };
    let stored = StoredContact {
        public_key: pk,
        name: display_name.clone(),
        role: 0,
        favorite: false,
        saved: true,
        claimed: false,
        deleted: false,
        rssi_dbm: 0,
        snr_x10: 0,
        hops: 0,
        last_seen_ts: (Instant::now().as_secs() & 0xFFFF_FFFF) as u32,
        location_e6: None,
    };
    let item = stored_contact_to_item(&stored);
    if let Some(slot) = heard_contacts.iter_mut().find(|(c, _, _)| c.public_key == pk) {
        let was_claimed = slot.0.claimed;
        slot.0 = stored.clone();
        slot.0.claimed = was_claimed;
        slot.1 = item;
        slot.1.claimed = was_claimed;
        slot.2 = Some(Instant::now());
    } else if heard_contacts.len() < 128 {
        heard_contacts.push((stored.clone(), item, Some(Instant::now())));
    }
    if !heard_nodes.iter().any(|(k, _)| *k == pk) && heard_nodes.len() < 128 {
        heard_nodes.push((pk, NodeRole::Chat));
    }
    let persisted = heard_contacts
        .iter()
        .find(|(c, _, _)| c.public_key == pk)
        .map(|(c, _, _)| c.clone())
        .unwrap_or(stored);
    let _ = contact_store.upsert(kv, &persisted);
    if ui.get_save_to_sd() {
        if let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) {
            let _ = sd_contact_archive.append_contact(service, &persisted);
        }
    }
    ui.set_nodes_heard(heard_nodes.len() as i32);
    sync_contacts_to_ui(ui, heard_contacts, contacts_filter, contacts_sort, contacts_search, contacts_page);
    show_toast(ui, "success", "Contact Saved", &display_name);
}

/// Deletes a contact (flash tombstone + optional SD) and drops its claim. Returns `true` if claim views need a refresh.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn delete_contact(
    ui: &MetisMeshWindow,
    node_id: i32,
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    heard_nodes: &mut alloc::vec::Vec<([u8; 32], NodeRole)>,
    contact_store: &mut ContactStore,
    kv: &mut InternalFlash,
    sd: &mut Option<sd::SdService>,
    sd_contact_archive: &mut history::SdAppendCursor,
    admin: &mut admin::AdminState,
    identity: &NodeIdentity,
    rng: &mut Rng,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
) -> bool {
    let Some(pos) = heard_contacts.iter().position(|(_, item, _)| item.node_id == node_id) else {
        return false;
    };
    let (removed, _, _) = heard_contacts.remove(pos);
    heard_nodes.retain(|(pk, _)| *pk != removed.public_key);
    let _ = contact_store.delete(kv, removed.public_key);
    let mut claims_changed = false;
    if admin.password(&removed.public_key).is_some() || removed.claimed {
        let _ = set_claim_state(
            admin, ui, identity, kv, rng, heard_contacts, contact_store, &removed.public_key, None,
        );
        claims_changed = true;
    }
    if ui.get_save_to_sd() {
        if let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) {
            let mut tomb = removed.clone();
            tomb.deleted = true;
            let _ = sd_contact_archive.append_contact(service, &tomb);
        }
    }
    let repeaters = heard_nodes.iter().filter(|(_, role)| *role == NodeRole::Repeater).count() as i32;
    ui.set_nodes_heard(heard_nodes.len() as i32);
    ui.set_repeaters_heard(repeaters);
    sync_contacts_to_ui(ui, heard_contacts, contacts_filter, contacts_sort, contacts_search, contacts_page);
    show_toast(ui, "info", "Contact Deleted", &removed.name);
    claims_changed
}

#[inline(never)]
fn wire_info_admin_callbacks(
    ui: &MetisMeshWindow,
    info_open: &Rc<Cell<Option<i32>>>,
    info_action: &Rc<Cell<Option<InfoAction>>>,
    ev: &Rc<admin::AdminEvents>,
) {
    let c = info_open.clone();
    ui.on_open_device_info(move |id| c.set(Some(id)));
    let c = info_action.clone();
    ui.on_device_info_add(move || c.set(Some(InfoAction::Add)));
    let c = info_action.clone();
    ui.on_device_info_toggle_favorite(move || c.set(Some(InfoAction::Favorite)));
    let c = info_action.clone();
    ui.on_device_info_claim(move || c.set(Some(InfoAction::Claim)));
    let c = info_action.clone();
    ui.on_device_info_unclaim(move || c.set(Some(InfoAction::Unclaim)));

    let e = ev.clone();
    ui.on_admin_select_claimed(move |id| e.select.set(Some(id)));
    let e = ev.clone();
    ui.on_admin_connect_saved(move || e.connect.set(Some(true)));
    let e = ev.clone();
    ui.on_admin_connect_blank(move || e.connect.set(Some(false)));
    let e = ev.clone();
    ui.on_admin_forget_password(move || e.forget.set(true));
    let e = ev.clone();
    ui.on_admin_open_section(move |s| e.section.set(Some(s)));
    let e = ev.clone();
    ui.on_admin_refresh_section(move || e.refresh.set(true));
    let e = ev.clone();
    ui.on_admin_send_radio_cmd(move |cmd| {
        *e.cli.borrow_mut() = Some((admin::CliKind::Radio, alloc::string::String::from(cmd.as_str())));
    });
    let e = ev.clone();
    ui.on_admin_confirm_reboot(move || {
        *e.cli.borrow_mut() = Some((admin::CliKind::Reboot, alloc::string::String::from("reboot")));
    });
    let e = ev.clone();
    ui.on_admin_setperm(move |cmd| {
        *e.cli.borrow_mut() = Some((admin::CliKind::Perm, alloc::string::String::from(cmd.as_str())));
    });
    let e = ev.clone();
    ui.on_admin_copy_pubkey(move || e.copy_pubkey.set(true));
    let e = ev.clone();
    ui.on_admin_set_position(move || e.set_position.set(true));
    let e = ev.clone();
    ui.on_admin_path_direct(move |on| e.path_direct.set(Some(on)));
    let e = ev.clone();
    ui.on_admin_apply_position(move |lat, lon| {
        *e.apply_position.borrow_mut() =
            Some((alloc::string::String::from(lat.as_str()), alloc::string::String::from(lon.as_str())));
    });
    let e = ev.clone();
    ui.on_admin_apply_radio(move |freq, bw, sf, cr, tx, repeat| {
        *e.apply_radio.borrow_mut() = Some(admin::RadioApply {
            freq: alloc::string::String::from(freq.as_str()),
            bw: alloc::string::String::from(bw.as_str()),
            sf: alloc::string::String::from(sf.as_str()),
            cr: alloc::string::String::from(cr.as_str()),
            tx: alloc::string::String::from(tx.as_str()),
            repeat,
        });
    });
    let e = ev.clone();
    ui.on_admin_apply_preset(move |name| {
        *e.apply_preset.borrow_mut() = Some(alloc::string::String::from(name.as_str()));
    });
    let e = ev.clone();
    ui.on_admin_change_admin_password(move |pw| {
        *e.password_change.borrow_mut() = Some((true, alloc::string::String::from(pw.as_str())));
    });
    let e = ev.clone();
    ui.on_admin_change_guest_password(move |pw| {
        *e.password_change.borrow_mut() = Some((false, alloc::string::String::from(pw.as_str())));
    });
    let e = ev.clone();
    ui.on_admin_confirm_save_password(move || e.confirm_save_password.set(true));
    let e = ev.clone();
    ui.on_admin_neighbor_remove(move |prefix| {
        *e.neighbor_remove.borrow_mut() = Some(alloc::string::String::from(prefix.as_str()));
    });
    let e = ev.clone();
    ui.on_admin_discover_neighbors(move || e.discover_neighbors.set(true));
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn admin_pump(
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    radio: &mut Option<Sx1262Radio>,
    dedup: &mut DedupCache<64>,
    tx_flood_total: &mut i32,
    airtime: &mut radio::AirtimeTracker,
    wall_clock: Option<(u32, Instant, u8)>,
    our_loc: Option<(i32, i32)>,
    admin: &mut admin::AdminState,
    events: &admin::AdminEvents,
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    terminal_events: &TerminalEvents,
    terminal_state: &mut TerminalState,
) {
    let wall_unix = wall_clock.map(|(base, at, _)| base.saturating_add(at.elapsed().as_secs() as u32));
    let mut link = admin::Link {
        ui,
        identity,
        radio,
        dedup,
        tx_flood_total,
        airtime,
        wall_unix,
        our_loc,
    };
    admin.drain(events, &mut link, heard);
    handle_terminal(ui, terminal_events, terminal_state, admin, &mut link, heard, wall_unix);
}

/// Terminal intent handler: drains async output (login results, CLI replies),
/// target switches, Clear, and command runs. Local commands answer from this
/// device's real state; remote commands go through [`admin::AdminState::terminal_command`],
/// which logs in with the saved admin password when needed.
#[inline(never)]
fn handle_terminal(
    ui: &MetisMeshWindow,
    ev: &TerminalEvents,
    state: &mut TerminalState,
    admin: &mut admin::AdminState,
    link: &mut admin::Link<'_, '_, '_, 64>,
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    wall_unix: Option<u32>,
) {
    for line in admin.take_terminal_lines() {
        term_push(state, ui, &line);
    }
    if ev.clear.take() {
        state.lines.clear();
        ui.set_terminal_lines(ModelRc::new(VecModel::from(
            alloc::vec::Vec::<SharedString>::new(),
        )));
    }
    if let Some(id) = ev.select.take() {
        if id == 0 {
            state.target = None;
            term_push(state, ui, "— This T-Deck (local) —");
        } else {
            let pk = admin.pubkey_for_node_id(id).or_else(|| {
                heard
                    .iter()
                    .find(|(c, item, _)| !c.deleted && c.claimed && item.node_id == id)
                    .map(|(c, _, _)| c.public_key)
            });
            match pk {
                Some(pk) => {
                    state.target = Some(pk);
                    let name = heard
                        .iter()
                        .find(|(c, _, _)| {
                            !c.deleted
                                && (c.public_key == pk || c.public_key[..8] == pk[..8])
                                && !is_placeholder_node_name(&c.name)
                        })
                        .map(|(c, _, _)| c.name.clone())
                        .unwrap_or_else(|| format!("Node-{:02X}{:02X}", pk[0], pk[1]));
                    term_push(
                        state,
                        ui,
                        &format!("— {name} (claimed) — first command logs in with the saved admin password"),
                    );
                }
                None => term_push(state, ui, "That device is no longer claimed."),
            }
        }
    }
    let cmd = ev.run.borrow_mut().take();
    if let Some(cmd) = cmd {
        let cmd = cmd.trim();
        if cmd.is_empty() {
            return;
        }
        term_push(state, ui, &format!("> {cmd}"));
        match state.target {
            None => local_terminal_cmd(ui, state, cmd, heard, wall_unix, *link.tx_flood_total),
            Some(pk) => admin.terminal_command(link, pk, cmd),
        }
    }
}

/// Answers a Terminal command from this device's own state (no radio TX).
#[inline(never)]
fn local_terminal_cmd(
    ui: &MetisMeshWindow,
    state: &mut TerminalState,
    cmd: &str,
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    wall_unix: Option<u32>,
    tx_flood_total: i32,
) {
    match cmd.to_ascii_lowercase().as_str() {
        "help" => {
            term_push(state, ui, "Local commands: help, ver, status, clock, neighbors, get radio, stats");
            term_push(state, ui, "Claimed target: any repeater CLI (get radio, get name, stats, clock, ver…)");
        }
        "ver" => term_push(
            state,
            ui,
            &format!(
                "{} · Metis Mesh OS v{} · ESP32-S3 · SX1262",
                ui.get_node_name(),
                env!("CARGO_PKG_VERSION")
            ),
        ),
        "status" => term_push(
            state,
            ui,
            &format!(
                "{} · Battery {}% · {} nodes heard · {} repeaters",
                ui.get_node_name(),
                ui.get_battery_pct().clamp(0, 100),
                ui.get_nodes_heard(),
                ui.get_repeaters_heard()
            ),
        ),
        "clock" => match wall_unix {
            Some(ts) => term_push(state, ui, &format!("Unix {ts} (GPS-synced clock)")),
            None => term_push(state, ui, "Clock not synced yet — waiting for a GPS fix"),
        },
        "neighbors" | "neighbours" => {
            let mut shown = 0;
            for (c, _, _) in heard.iter().filter(|(c, _, _)| !c.deleted) {
                if shown >= 8 {
                    break;
                }
                term_push(
                    state,
                    ui,
                    &format!("{} · {} dBm · {} hop(s)", c.name, c.rssi_dbm, c.hops),
                );
                shown += 1;
            }
            if shown == 0 {
                term_push(state, ui, "No nodes heard yet.");
            }
        }
        "get radio" => term_push(
            state,
            ui,
            &format!("LoRa preset: {} (Settings → Radio)", ui.get_lora_preset()),
        ),
        "advert" => {
            state.advert_request = true;
            term_push(state, ui, "Broadcasting node advert (Flood)…");
        }
        "reboot" => {
            state.reboot_request = true;
            term_push(state, ui, "Rebooting this T-Deck…");
        }
        "stats" => term_push(
            state,
            ui,
            &format!("Flood TX packets: {tx_flood_total} · {} nodes heard", ui.get_nodes_heard()),
        ),
        other => term_push(
            state,
            ui,
            &format!("Unknown local command '{other}'. Type 'help' — repeater CLI needs a claimed target."),
        ),
    }
}

/// Persists or aborts a Claim after AnonReq password verification completes.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn complete_claim_verify(
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    kv: &mut InternalFlash,
    rng: &mut Rng,
    admin: &mut admin::AdminState,
    claim_target: &Cell<Option<[u8; 32]>>,
    passphrase: &EntrySlot,
    heard_contacts: &mut [(StoredContact, ContactItem, Option<Instant>)],
    contact_store: &mut ContactStore,
) -> bool {
    let Some(outcome) = admin.take_claim_outcome() else {
        return false;
    };
    let _ = claim_target.take();
    let mut dirty = false;
    match outcome {
        admin::ClaimOutcome::Verified { pubkey, password } => {
            match set_claim_state(
                admin,
                ui,
                identity,
                kv,
                rng,
                heard_contacts,
                contact_store,
                &pubkey,
                Some(&password),
            ) {
                Ok(name) => {
                    show_toast(ui, "success", "Claimed", &name);
                    ui.set_admin_screen(0);
                }
                Err(e) => show_toast(ui, "error", "Claim failed", e),
            }
            dirty = true;
        }
        admin::ClaimOutcome::Failed(msg) => {
            show_toast(ui, "error", "Claim failed", msg);
        }
    }
    passphrase_ui::close(ui, passphrase);
    dirty
}

/// Persists what Admin learned from the repeater: real name/position become
/// stored contacts (replacing `Node-XXXX`), and a verified new admin password
/// replaces the saved claim credential.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn apply_admin_outcomes(
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    kv: &mut InternalFlash,
    rng: &mut Rng,
    admin: &mut admin::AdminState,
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    contact_store: &mut ContactStore,
    sd: &mut Option<sd::SdService>,
    sd_contact_archive: &mut history::SdAppendCursor,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
) -> bool {
    let mut changed = false;
    for outcome in admin.take_outcomes() {
        match outcome {
            admin::AdminOutcome::ContactNameLearned { pubkey, name } => {
                changed = true;
                persist_learned_contact(
                    ui,
                    kv,
                    admin,
                    heard_contacts,
                    contact_store,
                    sd,
                    sd_contact_archive,
                    contacts_filter,
                    contacts_sort,
                    contacts_search,
                    contacts_page,
                    &pubkey,
                    Some(name),
                    None,
                );
            }
            admin::AdminOutcome::ContactPositionLearned { pubkey, lat_e6, lon_e6 } => {
                changed = true;
                persist_learned_contact(
                    ui,
                    kv,
                    admin,
                    heard_contacts,
                    contact_store,
                    sd,
                    sd_contact_archive,
                    contacts_filter,
                    contacts_sort,
                    contacts_search,
                    contacts_page,
                    &pubkey,
                    None,
                    Some((lat_e6, lon_e6)),
                );
            }
            admin::AdminOutcome::AdminPasswordChanged { pubkey, new_password } => {
                match set_claim_state(
                    admin,
                    ui,
                    identity,
                    kv,
                    rng,
                    heard_contacts,
                    contact_store,
                    &pubkey,
                    Some(&new_password),
                ) {
                    Ok(_) => {
                        changed = true;
                        show_toast(ui, "success", "Admin", "Saved login updated to new password")
                    }
                    Err(e) => show_toast(ui, "error", "Admin", e),
                }
            }
        }
    }
    changed
}

/// Transfer screen intent flags (Slint callbacks only set these; the main
/// loop's `pump_transfer` does the BLE/persistence work).
#[derive(Default)]
struct TransferEvents {
    scan: Cell<bool>,
    send_to: Cell<Option<i32>>,
    decide: Cell<Option<bool>>,
    enable_bt: Cell<bool>,
    /// Mode switch from the app: Some(true) = Send, Some(false) = Receive.
    mode: Cell<Option<bool>>,
}

/// Firmware-side Contact Exchange screen state, owned by the main loop.
#[derive(Default)]
struct TransferState {
    /// Entry initialisation done for the current screen visit.
    ble_started: bool,
    /// Mode the current BLE work belongs to (true = receive/advertising).
    mode_recv: bool,
    /// Receive advertising actually requested (false while Bluetooth is off).
    recv_advertising: bool,
    open_since: Option<Instant>,
    timed_out: bool,
    peers: alloc::vec::Vec<wireless::XferPeer>,
    /// Contact awaiting the user's Save/Decline: (contact, arrival, sender
    /// BLE addr, sender addr is random). The address targets the return card.
    pending: Option<(StoredContact, Instant, [u8; 6], bool)>,
    /// Peer we last sent our card to: (addr, random, display name).
    last_sent: Option<([u8; 6], bool, alloc::string::String)>,
    /// Deadline while we wait for the other device's card to come back
    /// after a successful send (mutual exchange, auto-saved on arrival).
    expect_return: Option<Instant>,
    /// We are advertising (Xfer) purely to receive the return card.
    return_listening: bool,
    /// We queued our card back to a device whose card we just saved; the
    /// next send result belongs to that return leg.
    return_in_flight: bool,
    /// Presentation snapshot read by the `.mapp` host each tick (the engine
    /// owns these; nothing is pushed to Slint properties any more).
    status: alloc::string::String,
    countdown: i32,
    incoming_name: alloc::string::String,
    incoming_detail: alloc::string::String,
}

/// Terminal screen intent flags (Slint callbacks only set these; the main
/// loop's `handle_terminal` does the work).
#[derive(Default)]
struct TerminalEvents {
    select: Cell<Option<i32>>,
    run: RefCell<Option<alloc::string::String>>,
    clear: Cell<bool>,
}

/// Terminal screen state: selected target (`None` = this T-Deck) + lines.
#[derive(Default)]
struct TerminalState {
    target: Option<[u8; 32]>,
    lines: alloc::vec::Vec<SharedString>,
    /// Local `advert` quick command asked for a Flood advert TX.
    advert_request: bool,
    /// Local `reboot` quick command asked for a device restart.
    reboot_request: bool,
}

/// Appends terminal output (splitting multi-line replies) and syncs the model.
fn term_push(state: &mut TerminalState, ui: &MetisMeshWindow, text: &str) {
    for line in text.lines() {
        state.lines.push(SharedString::from(line));
    }
    if state.lines.len() > 80 {
        let drop = state.lines.len() - 80;
        state.lines.drain(0..drop);
    }
    ui.set_terminal_lines(ModelRc::new(VecModel::from(state.lines.clone())));
}

/// The "My Card" contact offered as a send source: our identity key, the
/// Settings node name and the Chat role. Never carries claim/RF state.
fn my_card_contact(ui: &MetisMeshWindow, identity: &NodeIdentity) -> StoredContact {
    StoredContact {
        public_key: identity.public_key_bytes(),
        name: alloc::string::String::from(ui.get_node_name().as_str()),
        role: 0,
        favorite: false,
        saved: true,
        claimed: false,
        deleted: false,
        rssi_dbm: 0,
        snr_x10: 0,
        hops: 0,
        last_seen_ts: 0,
        location_e6: None,
    }
}

/// Drain pending wireless-task events (Wi-Fi state/scan, Market, BLE, Xfer,
/// map tiles). Extracted from the main task: inlined, its string literals push
/// the embassy main-task function past the Xtensa L32R literal range.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn drain_wireless_events(
    ui: &MetisMeshWindow,
    kv: &mut InternalFlash,
    pending_wifi_pass: &Rc<RefCell<Option<alloc::string::String>>>,
    wifi_connected_toast_sent: &mut bool,
    market_rt: &mut apps::MarketRuntime,
    market_banner_until: &mut Option<Instant>,
    launcher_apps: &Rc<RefCell<alloc::vec::Vec<AppShortcut>>>,
    flash_fs: &mut flash_fs::FlashFs,
    sd: &mut Option<sd::SdService>,
    transfer_state: &mut TransferState,
    map_state: &mut maps::MapState,
    contact_store: &mut ContactStore,
    sd_contact_archive: &mut history::SdAppendCursor,
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
) {
while let Ok(ev) = wireless::WIRELESS_EVENTS.try_receive() {
    if let wireless::WirelessEvent::BtBondsChanged(blob) = &ev {
        match storage::save_ble_bonds(kv, blob) {
            Ok(()) => println!("Metis Mesh OS: BLE bonds saved ({} bytes)", blob.len()),
            Err(e) => println!("Metis Mesh OS: BLE bond save failed ({e:?})"),
        }
    }
    match ev {
        wireless::WirelessEvent::WifiState {
            connected,
            ssid,
            status,
        } => {
            ui.set_wifi_status(SharedString::from(status.as_str()));
            if connected && !ssid.is_empty() {
                ui.set_wifi_ssid(SharedString::from(ssid.as_str()));
                if let Some(pass) = pending_wifi_pass.borrow_mut().take() {
                    ui.set_wifi_saved_passphrase(SharedString::from(pass.as_str()));
                }
                if !*wifi_connected_toast_sent {
                    *wifi_connected_toast_sent = true;
                    show_toast(&ui, "success", "Wi-Fi Connected", &ssid);
                }
            } else if !connected {
                *wifi_connected_toast_sent = false;
            }
        }
        wireless::WirelessEvent::WifiScanResults(aps) => {
            ui.set_wifi_scanning(false);
            let rows: alloc::vec::Vec<WifiNetworkItem> = aps
                .into_iter()
                .map(|ap| WifiNetworkItem {
                    ssid: SharedString::from(ap.ssid.as_str()),
                    rssi: SharedString::from(format!("{} dBm", ap.rssi).as_str()),
                    secured: ap.secured,
                })
                .collect();
            ui.set_wifi_networks(ModelRc::new(VecModel::from(rows)));
        }
        wireless::WirelessEvent::WifiError(msg) => {
            ui.set_wifi_scanning(false);
            show_toast(&ui, "error", "Wi-Fi", &msg);
        }
        wireless::WirelessEvent::MarketCatalog(cat) => {
            let total = cat.apps.len();
            let sd_mounted = sd.as_ref().is_some_and(|s| s.is_mounted());
            market_rt.catalog = Some(cat);
            market_rt.sync_models(ui, sd_mounted);
            market_rt.enqueue_newer_updates(sd_mounted);
            if market_rt.begin_next_update(ui) {
                *market_banner_until = None;
            } else {
                ui.set_market_syncing(false);
                let avail = slint::Model::row_count(&ui.get_market_online_apps());
                let skipped = market_rt.updates_failed;
                let msg = if skipped > 0 {
                    format!("GitHub synced: {skipped} update(s) need the microSD card")
                } else if avail > 0 {
                    format!("GitHub synced: {avail} app(s) available")
                } else {
                    format!("GitHub synced: all {total} app(s) up to date")
                };
                ui.set_market_status_banner(SharedString::from(msg.as_str()));
                ui.set_market_status_is_error(skipped > 0);
                *market_banner_until = Some(Instant::now() + Duration::from_secs(4));
            }
        }
        wireless::WirelessEvent::MarketDownloaded { file, bytes } => {
            let from_queue = market_rt.download_is_inflight(&file);
            match apps::install_downloaded_bundle(
                &file,
                &bytes,
                ui.get_save_to_sd(),
                flash_fs,
                sd.as_mut(),
                &market_rt.installed,
            ) {
                Ok(msg) => {
                    market_rt.rescan_and_sync(&ui, &launcher_apps, flash_fs, sd.as_mut());
                    if from_queue {
                        market_rt.updates_applied = market_rt.updates_applied.saturating_add(1);
                        market_rt.update_inflight = None;
                        if !market_rt.begin_next_update(ui) {
                            let summary = apps::update_queue_summary(market_rt);
                            ui.set_market_syncing(false);
                            ui.set_market_status_banner(SharedString::from(summary.as_str()));
                            ui.set_market_status_is_error(market_rt.updates_failed > 0);
                            *market_banner_until = Some(Instant::now() + Duration::from_secs(4));
                            show_toast(&ui, "success", "Metis Market", &summary);
                        }
                    } else {
                        ui.set_market_syncing(false);
                        ui.set_market_status_banner(SharedString::from(msg.as_str()));
                        ui.set_market_status_is_error(false);
                        *market_banner_until = Some(Instant::now() + Duration::from_secs(4));
                        show_toast(&ui, "success", "Metis Market", &msg);
                    }
                }
                Err(err) => {
                    if from_queue {
                        market_rt.updates_failed = market_rt.updates_failed.saturating_add(1);
                        market_rt.update_inflight = None;
                        if !market_rt.begin_next_update(ui) {
                            let summary = apps::update_queue_summary(market_rt);
                            ui.set_market_syncing(false);
                            ui.set_market_status_banner(SharedString::from(summary.as_str()));
                            ui.set_market_status_is_error(true);
                            *market_banner_until = Some(Instant::now() + Duration::from_secs(6));
                            show_toast(&ui, "error", "Metis Market", &summary);
                        }
                    } else {
                        ui.set_market_syncing(false);
                        ui.set_market_status_banner(SharedString::from(err.as_str()));
                        ui.set_market_status_is_error(true);
                        *market_banner_until = Some(Instant::now() + Duration::from_secs(6));
                        show_toast(&ui, "error", "Metis Market", &err);
                    }
                }
            }
        }
        wireless::WirelessEvent::MarketNetError(msg) => {
            ui.set_market_syncing(false);
            ui.set_market_status_banner(SharedString::from(msg.as_str()));
            ui.set_market_status_is_error(true);
            *market_banner_until = Some(Instant::now() + Duration::from_secs(6));
            show_toast(&ui, "error", "Metis Market", &msg);
        }
        wireless::WirelessEvent::MapTileFetched { topo, z, x, y, bytes } => {
            handle_map_tile_fetched(ui, map_state, sd, topo, z, x, y, &bytes);
        }
        wireless::WirelessEvent::MapTilesFetchDone { ok, failed } => {
            handle_map_tiles_done(ui, map_state, ok, failed);
        }
        wireless::WirelessEvent::BtState { status, connected } => {
            ui.set_bt_status(SharedString::from(status.as_str()));
            ui.set_bt_connected(connected);
        }
        wireless::WirelessEvent::BtScanResults(devs) => {
            ui.set_bt_scanning(false);
            let rows: alloc::vec::Vec<BleDeviceItem> = devs
                .into_iter()
                .map(|d| BleDeviceItem {
                    name: SharedString::from(d.name.as_str()),
                    addr: SharedString::from(d.addr.as_str()),
                    rssi: SharedString::from(format!("{} dBm", d.rssi).as_str()),
                    companion: d.companion,
                })
                .collect();
            ui.set_bt_devices(ModelRc::new(VecModel::from(rows)));
        }
        wireless::WirelessEvent::BtError(msg) => {
            ui.set_bt_scanning(false);
            show_toast(&ui, "error", "Bluetooth LE", &msg);
        }
        // Persisted above, before the match; here only the UI count is refreshed.
        wireless::WirelessEvent::BtBondsChanged(blob) => {
            ui.set_bt_bond_count(bond_count(&blob));
        }
        wireless::WirelessEvent::XferPeers(peers) => {
            transfer_state.peers = peers;
            if ui.get_market_active_app_id().as_str() == "contact_exchange" {
                transfer_state.status = alloc::string::String::from(
                    if transfer_state.peers.is_empty() {
                        "No devices found — open Receive on the other device"
                    } else {
                        "Nearby devices — tap Exchange to swap cards"
                    },
                );
            }
        }
        wireless::WirelessEvent::XferIncoming(bytes, from_addr, from_random) => {
            let xfer_open = ui.get_market_active_app_id().as_str() == "contact_exchange";
            match metis_mesh_core::transfer::decode_contact_envelope(&bytes) {
                // Return leg of an exchange we started: we already chose
                // this device, so save its card without a second prompt.
                Some(contact)
                    if xfer_open && transfer_state.expect_return.is_some() =>
                {
                    let name = if contact.name.trim().is_empty() {
                        alloc::string::String::from("contact")
                    } else {
                        contact.name.clone()
                    };
                    save_received_contact(
                        ui,
                        kv,
                        contact_store,
                        sd,
                        sd_contact_archive,
                        heard_contacts,
                        contact,
                        contacts_filter,
                        contacts_sort,
                        contacts_search,
                        contacts_page,
                    );
                    wireless::send_cmd(wireless::WirelessCmd::XferDecision(true));
                    transfer_state.expect_return = None;
                    transfer_state.return_listening = false;
                    wireless::send_cmd(wireless::WirelessCmd::XferReceiveStop);
                    transfer_state.status =
                        format!("Exchange complete — {name} saved. You can DM them now.");
                    show_toast(
                        &ui,
                        "success",
                        "Contact Exchange",
                        &format!("{name} is in your Contacts"),
                    );
                }
                Some(contact)
                    if xfer_open && transfer_state.pending.is_none() =>
                {
                    let role = match contact.role {
                        1 => "Repeater",
                        2 => "Room server",
                        _ => "Companion",
                    };
                    let mut detail = format!(
                        "{role} · key {}…",
                        bytes_to_hex_upper(&contact.public_key[..4])
                    );
                    if contact.location_e6.is_some() {
                        detail.push_str(" · position included");
                    }
                    transfer_state.incoming_name =
                        if contact.name.trim().is_empty() {
                            alloc::string::String::from("Unknown contact")
                        } else {
                            contact.name.clone()
                        };
                    transfer_state.incoming_detail = detail;
                    transfer_state.status =
                        alloc::string::String::from("Incoming contact…");
                    transfer_state.pending =
                        Some((contact, Instant::now(), from_addr, from_random));
                }
                Some(_) => {
                    // Not on the Contact Exchange screen (or already deciding):
                    // never save without the user's confirmation.
                    wireless::send_cmd(wireless::WirelessCmd::XferDecision(false));
                }
                None => {
                    wireless::send_cmd(wireless::WirelessCmd::XferDecision(false));
                    show_toast(
                        &ui,
                        "error",
                        "Contact Exchange",
                        "Received unreadable contact data",
                    );
                }
            }
        }
        wireless::WirelessEvent::XferSendResult(ok, msg) => {
            if transfer_state.return_in_flight {
                // This result is our card going back to a device whose
                // card we just saved — not a fresh send of ours.
                transfer_state.return_in_flight = false;
                let text = if ok {
                    "Exchange complete — your card was sent back"
                } else {
                    "Saved their card, but sending yours back failed"
                };
                transfer_state.status = alloc::string::String::from(text);
                show_toast(
                    &ui,
                    if ok { "success" } else { "warn" },
                    "Contact Exchange",
                    text,
                );
            } else if ok {
                // Our card was saved by the other device. Now listen
                // briefly for their card coming back so the exchange
                // completes both ways.
                let peer_name = transfer_state
                    .last_sent
                    .take()
                    .map(|(_, _, n)| n)
                    .unwrap_or_else(|| alloc::string::String::from("device"));
                transfer_state.expect_return =
                    Some(Instant::now() + Duration::from_secs(25));
                transfer_state.return_listening = true;
                wireless::send_cmd(wireless::WirelessCmd::XferReceiveStart);
                transfer_state.status =
                    format!("{peer_name} saved your card — waiting for theirs…");
                show_toast(&ui, "success", "Contact Exchange", &msg);
            } else {
                transfer_state.last_sent = None;
                transfer_state.status = msg.clone();
                show_toast(&ui, "warn", "Contact Exchange", &msg);
            }
        }
        wireless::WirelessEvent::XferState(msg) => {
            transfer_state.status = msg;
        }
    }
}
}

/// Persist a contact the user accepted on the Receive screen. Mirrors the
/// learned-contact path: heard-list merge (keeping local claim/favorite),
/// flash upsert (errors logged, never silent), optional SD archive, UI sync.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn save_received_contact(
    ui: &MetisMeshWindow,
    kv: &mut InternalFlash,
    contact_store: &mut ContactStore,
    sd: &mut Option<sd::SdService>,
    sd_contact_archive: &mut history::SdAppendCursor,
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    mut stored: StoredContact,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
) {
    stored.saved = true;
    if let Some(entry) = heard_contacts
        .iter_mut()
        .find(|(c, _, _)| !c.deleted && c.public_key[..8] == stored.public_key[..8])
    {
        stored.claimed = entry.0.claimed;
        stored.favorite = entry.0.favorite;
        entry.0 = stored.clone();
        entry.1 = stored_contact_to_item(&stored);
    } else if heard_contacts.len() < 128 || evict_stalest_disposable(heard_contacts) {
        let item = stored_contact_to_item(&stored);
        heard_contacts.push((stored.clone(), item, Some(Instant::now())));
    }
    match contact_store.upsert(kv, &stored) {
        Ok(()) => println!("Metis Mesh OS: contact upserted via Transfer: {}", stored.name),
        Err(e) => println!("Metis Mesh OS: Transfer contact persist failed ({e:?})"),
    }
    if ui.get_save_to_sd() {
        if let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) {
            if let Err(e) = sd_contact_archive.append_contact(service, &stored) {
                println!("Metis Mesh OS: Transfer contact SD archive failed ({e:?})");
            }
        }
    }
    sync_contacts_to_ui(
        ui,
        heard_contacts,
        contacts_filter,
        contacts_sort,
        contacts_search,
        contacts_page,
    );
}

/// Transfer screen lifecycle pump: screen/mode entry starts the right BLE
/// work, leaving stops it, screens time out after 60 s, and an unanswered
/// Registers the Maps app callbacks (intent flags only). Out of the main
/// task body for Xtensa L32R literal-range headroom.
#[inline(never)]
fn wire_map_callbacks(
    ui: &MetisMeshWindow,
    download: &Rc<Cell<bool>>,
    refresh: &Rc<Cell<bool>>,
    filter: &Rc<RefCell<alloc::string::String>>,
    pan: &Rc<RefCell<(f32, f32)>>,
) {
    let download = download.clone();
    ui.on_download_map_tiles(move || download.set(true));
    let refresh = refresh.clone();
    ui.on_refresh_map_tiles(move || refresh.set(true));
    let filter = filter.clone();
    ui.on_filter_map_contacts(move |q| {
        *filter.borrow_mut() = alloc::string::String::from(q.as_str());
    });
    let pan = pan.clone();
    ui.on_pan_map(move |dx, dy| {
        let mut acc = pan.borrow_mut();
        acc.0 += dx;
        acc.1 += dy;
    });
}

/// One downloaded tile PNG arrived: decode + store on SD, update progress.
/// Kept out of the main task body for Xtensa L32R literal-range headroom.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn handle_map_tile_fetched(
    ui: &MetisMeshWindow,
    state: &mut maps::MapState,
    sd: &mut Option<sd::SdService>,
    topo: bool,
    z: u8,
    x: u32,
    y: i32,
    bytes: &[u8],
) {
    state.download_saved += 1;
    let saved = state.download_saved;
    let total = state.download_total;
    let detail = match sd.as_mut().filter(|s| s.is_mounted()) {
        Some(service) => match maps::store_tile(service, topo, z, x, y, bytes) {
            Ok(path) => {
                state.tiles_dirty = true;
                println!("map: tile saved to {path}");
                format!("Saving tiles {saved}/{total}…")
            }
            Err(e) => {
                println!("map: tile z{z} {x}/{y} not saved: {e}");
                format!("Tile save failed: {e}")
            }
        },
        None => alloc::string::String::from("SD card removed during download"),
    };
    ui.set_map_download_detail(SharedString::from(detail.as_str()));
}

/// A tile batch finished: clear the downloading flag and report the tally.
#[inline(never)]
fn handle_map_tiles_done(ui: &MetisMeshWindow, state: &mut maps::MapState, ok: u32, failed: u32) {
    state.downloading = false;
    ui.set_map_downloading(false);
    state.tiles_dirty = true;
    state.force_compose = true;
    let detail = if ok == 0 && failed > 0 {
        format!("Download failed ({failed} tile(s)) — check Wi-Fi")
    } else if failed > 0 {
        format!("Saved {ok} tile(s) on SD • {failed} failed")
    } else {
        format!("Saved {ok} tile(s) on SD")
    };
    ui.set_map_download_detail(SharedString::from(detail.as_str()));
    // No toast: batches fire automatically on open/pan/zoom, so a popup per
    // batch is spam. Progress/result lives in the Maps detail line above,
    // and the serial log keeps the full record.
    println!("map: download batch done ({detail})");
}

/// Queues a fetch for the viewport tiles missing from SD around `center`.
/// Returns true when a fetch was started. Cache-first: tiles already on SD
/// are never re-fetched. Shared by the Download button and the automatic
/// on-open download so both paths behave identically.
#[inline(never)]
fn start_map_tile_download(
    ui: &MetisMeshWindow,
    state: &mut maps::MapState,
    sd: &mut Option<sd::SdService>,
    center: (f64, f64),
    zoom: u32,
    topo: bool,
) -> bool {
    let missing = sd
        .as_mut()
        .map(|service| maps::missing_viewport_tiles(service, center, zoom, topo))
        .unwrap_or_default();
    if missing.is_empty() {
        return false;
    }
    state.downloading = true;
    state.download_total = missing.len() as u32;
    state.download_saved = 0;
    ui.set_map_downloading(true);
    ui.set_map_download_detail(SharedString::from(
        format!("Downloading {} tile(s)…", missing.len()).as_str(),
    ));
    println!(
        "map: downloading {} viewport tile(s) at Z{zoom} ({:.4},{:.4})",
        missing.len(),
        center.0,
        center.1
    );
    wireless::send_cmd(wireless::WirelessCmd::MapTilesFetch { tiles: missing });
    true
}

/// Maps app pump: keeps the availability gate honest (Wi-Fi connected + SD
/// tiles), starts viewport tile downloads, and recomposes/pins on change.
/// Runs cheap checks only while the Map app is open.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn pump_map(
    ui: &MetisMeshWindow,
    state: &mut maps::MapState,
    sd: &mut Option<sd::SdService>,
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    gps: Option<(f64, f64)>,
    download_flag: &Cell<bool>,
    refresh_flag: &Cell<bool>,
    filter: &RefCell<alloc::string::String>,
    focus: &RefCell<Option<(f64, f64)>>,
    pan: &RefCell<(f32, f32)>,
) {
    let open = ui.get_active_app().as_str() == "map";
    let open_edge = open && !state.was_open;
    state.was_open = open;
    if !open {
        let _ = download_flag.replace(false);
        let _ = refresh_flag.replace(false);
        let _ = pan.replace((0.0, 0.0));
        return;
    }

    let wifi_connected = ui.get_wifi_status().as_str().starts_with("Connected:");
    let sd_mounted = sd.as_ref().is_some_and(|s| s.is_mounted());

    // Center: explicit focus (GPS chip / Contacts-on-Map) wins, then GPS
    // follow, then any located contact so the app opens somewhere real.
    if let Some(f) = focus.borrow_mut().take() {
        state.center = Some(f);
        state.force_compose = true;
        println!("map: center focused at {:.4},{:.4}", f.0, f.1);
    } else if ui.get_map_auto_follow() {
        if let Some(g) = gps {
            if state.center != Some(g) {
                state.center = Some(g);
            }
        }
    }
    if state.center.is_none() {
        state.center = heard.iter().find_map(|(c, _, _)| {
            c.location_e6
                .map(|(la, lo)| (f64::from(la) / 1_000_000.0, f64::from(lo) / 1_000_000.0))
        });
    }

    if state.tiles_dirty {
        state.tiles_on_sd = if sd_mounted {
            sd.as_mut().map(maps::count_tiles_on_sd).unwrap_or(0)
        } else {
            0
        };
        state.tiles_dirty = false;
        state.force_compose = true;
    }
    let avail = maps::availability_for(
        wifi_connected,
        sd_mounted,
        state.tiles_on_sd,
        state.center.is_some(),
    );
    let prev_avail = state.availability;
    maps::push_availability(ui, state, avail);

    let zoom = ui.get_map_zoom().clamp(6, 16) as u32;
    let topo = ui.get_map_topo();
    let night = ui.get_map_night_mode();

    if download_flag.replace(false) && !state.downloading {
        if !wifi_connected {
            ui.set_map_download_detail(SharedString::from("Wi-Fi is not connected"));
        } else if !sd_mounted {
            ui.set_map_download_detail(SharedString::from("No microSD card mounted"));
        } else if let Some(center) = state.center {
            if !start_map_tile_download(ui, state, sd, center, zoom, topo) {
                ui.set_map_download_detail(SharedString::from("This view is already saved on SD"));
                state.force_compose = true;
            }
        } else {
            ui.set_map_download_detail(SharedString::from(
                "Waiting for GPS fix or a located contact",
            ));
        }
    }

    // Pan: the UI reports each drag's pixel offset; shift the center by it
    // so the newly exposed area is composed (and auto-downloaded below)
    // like any other view change. Tiles already on SD are reused — the
    // compositor reads them fresh each time and RAM only ever holds the
    // single 320x216 frame, so panning back costs no network at all.
    let (pan_dx, pan_dy) = pan.replace((0.0, 0.0));
    if pan_dx.abs() >= 6.0 || pan_dy.abs() >= 6.0 {
        if let Some(center) = state.center {
            let shifted = metis_mesh_core::map_tiles::shift_center_px(
                center.0,
                center.1,
                zoom,
                f64::from(pan_dx),
                f64::from(pan_dy),
            );
            if shifted != center {
                state.center = Some(shifted);
                state.force_compose = true;
                println!("map: panned to {:.4},{:.4}", shifted.0, shifted.1);
            }
        }
    }

    // Auto-download: when Maps opens (or the view/center/style changes, or
    // the gate newly reaches the no-tiles state) with Wi-Fi connected, an SD
    // card mounted, and a known center, fetch the missing viewport tiles
    // right away so the map appears around the current position without a
    // tap. Each view is auto-fetched at most once — a failed batch is left
    // for the manual Download button instead of retrying in a loop.
    let view_key = state.center.map(|(lat, lon)| {
        (
            (lat * 10_000.0) as i32,
            (lon * 10_000.0) as i32,
            zoom as i32,
            topo,
        )
    });
    let became_tileless = avail == maps::AVAIL_NO_TILES && prev_avail != maps::AVAIL_NO_TILES;
    if (open_edge || became_tileless || view_key != state.auto_view_key)
        && wifi_connected
        && sd_mounted
        && !state.downloading
    {
        state.auto_view_key = view_key;
        if let Some(center) = state.center {
            if start_map_tile_download(ui, state, sd, center, zoom, topo) {
                println!("map: auto-download started for the current view");
            }
        }
    }

    if refresh_flag.replace(false) {
        state.force_compose = true;
    }
    if let Some((lat, lon)) = state.center {
        ui.set_map_coords_label(SharedString::from(format!("{lat:.4}, {lon:.4}").as_str()));
    }

    let query = filter.borrow().clone();
    let query_changed = query != state.query;
    if query_changed {
        state.query = query;
    }

    let composed = maps::compose_if_needed(ui, state, sd, zoom, topo, night);
    if open_edge || composed || query_changed {
        maps::sync_contacts_and_pins(ui, state, heard, gps, zoom);
    }
}

/// incoming contact is declined after 30 s so senders never hang.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn pump_transfer(
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    ev: &TransferEvents,
    state: &mut TransferState,
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    contact_store: &mut ContactStore,
    kv: &mut InternalFlash,
    sd: &mut Option<sd::SdService>,
    sd_contact_archive: &mut history::SdAppendCursor,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
) {
    // The Contact Exchange screen is the seeded `XFER.MAP` app in the Market
    // player; the exchange only lives while that app is on screen.
    if ui.get_market_active_app_id().as_str() != "contact_exchange" {
        if state.recv_advertising || state.return_listening {
            wireless::send_cmd(wireless::WirelessCmd::XferReceiveStop);
        }
        if state.pending.take().is_some() {
            wireless::send_cmd(wireless::WirelessCmd::XferDecision(false));
        }
        state.ble_started = false;
        state.recv_advertising = false;
        state.return_listening = false;
        state.expect_return = None;
        state.last_sent = None;
        state.open_since = None;
        state.timed_out = false;
        // The app restarts in Receive (fresh VM registers), so the engine does too.
        state.mode_recv = true;
        return;
    }
    // Mode flips from the app restart the new mode's BLE work below.
    if let Some(send) = ev.mode.take() {
        state.mode_recv = !send;
        state.ble_started = false;
    }
    let recv = state.mode_recv;
    let bt_on = ui.get_bt_on();
    // Screen (re)entry or Receive/Send switch: (re)start this mode's BLE work.
    if !state.ble_started || state.mode_recv != recv {
        if state.recv_advertising || state.return_listening {
            wireless::send_cmd(wireless::WirelessCmd::XferReceiveStop);
            state.recv_advertising = false;
            state.return_listening = false;
        }
        state.expect_return = None;
        state.mode_recv = recv;
        state.ble_started = true;
        state.timed_out = false;
        state.open_since = Some(Instant::now());
        if recv {
            if bt_on {
                wireless::send_cmd(wireless::WirelessCmd::XferReceiveStart);
                state.recv_advertising = true;
                state.status = alloc::string::String::from("Advertising — waiting for a contact card");
            } else {
                state.status = alloc::string::String::from("Bluetooth is off");
            }
        } else if bt_on {
            wireless::send_cmd(wireless::WirelessCmd::XferScanReceivers);
            state.status = alloc::string::String::from("Scanning for nearby devices…");
        } else {
            state.status = alloc::string::String::from("Bluetooth is off");
        }
    }
    // Bluetooth switched on while sitting on the Receive screen.
    if recv && bt_on && !state.recv_advertising && !state.timed_out {
        wireless::send_cmd(wireless::WirelessCmd::XferReceiveStart);
        state.recv_advertising = true;
        state.status = alloc::string::String::from("Advertising — waiting for a contact card");
    }
    if !bt_on {
        state.recv_advertising = false;
    }
    // 60 s screen timeout: stop advertising and require a flip/re-entry.
    if let Some(since) = state.open_since {
        let elapsed = since.elapsed().as_secs();
        state.countdown = if state.timed_out {
            0
        } else {
            (60i64 - elapsed as i64).max(0) as i32
        };
        if elapsed >= 60 && !state.timed_out {
            state.timed_out = true;
            if state.recv_advertising || state.return_listening {
                wireless::send_cmd(wireless::WirelessCmd::XferReceiveStop);
                state.recv_advertising = false;
                state.return_listening = false;
            }
            state.expect_return = None;
            state.status = alloc::string::String::from("Timed out — flip Receive/Send to restart");
        }
    }
    // Return-card wait expired: our card landed, theirs never arrived.
    if let Some(deadline) = state.expect_return {
        if Instant::now() >= deadline {
            state.expect_return = None;
            if state.return_listening {
                wireless::send_cmd(wireless::WirelessCmd::XferReceiveStop);
                state.return_listening = false;
            }
            state.status = alloc::string::String::from(
                "They saved your card, but theirs didn't arrive — try Exchange again",
            );
        }
    }
    if ev.enable_bt.take() {
        // The existing settings-diff watcher sends SetBtEnabled (node name).
        ui.set_bt_on(true);
        state.status = alloc::string::String::from("Starting Bluetooth…");
    }
    if ev.scan.take() {
        if !bt_on {
            show_toast(ui, "warn", "Contact Exchange", "Turn Bluetooth on first");
        } else if !state.timed_out {
            wireless::send_cmd(wireless::WirelessCmd::XferScanReceivers);
            state.status = alloc::string::String::from("Scanning for nearby devices…");
        }
    }
    if let Some(idx) = ev.send_to.take() {
        if !bt_on {
            show_toast(ui, "warn", "Contact Exchange", "Turn Bluetooth on first");
        } else if let Some(peer) = state.peers.get(idx as usize) {
            // Exchange always sends this device's own card (My Card).
            let (addr, random) = (peer.addr, peer.random);
            let peer_name = if peer.name.trim().is_empty() {
                alloc::string::String::from("Metis T-Deck")
            } else {
                peer.name.clone()
            };
            let payload =
                metis_mesh_core::transfer::encode_contact_envelope(&my_card_contact(ui, identity));
            state.last_sent = Some((addr, random, peer_name.clone()));
            wireless::send_cmd(wireless::WirelessCmd::XferSendContact {
                addr,
                random,
                payload,
            });
            state.status = format!("Sending your card to {peer_name}…");
        }
    }
    if let Some(ok) = ev.decide.take() {
        if let Some((contact, _, from_addr, from_random)) = state.pending.take() {
            if ok {
                let name = if contact.name.trim().is_empty() {
                    alloc::string::String::from("contact")
                } else {
                    contact.name.clone()
                };
                save_received_contact(
                    ui,
                    kv,
                    contact_store,
                    sd,
                    sd_contact_archive,
                    heard_contacts,
                    contact,
                    contacts_filter,
                    contacts_sort,
                    contacts_search,
                    contacts_page,
                );
                wireless::send_cmd(wireless::WirelessCmd::XferDecision(true));
                // Complete the exchange: send our card back to the sender so
                // both devices end up in each other's Contacts (DM-ready).
                let payload = metis_mesh_core::transfer::encode_contact_envelope(
                    &my_card_contact(ui, identity),
                );
                state.return_in_flight = true;
                wireless::send_cmd(wireless::WirelessCmd::XferSendContact {
                    addr: from_addr,
                    random: from_random,
                    payload,
                });
                state.status = alloc::string::String::from("Saved — sending your card back…");
                show_toast(ui, "success", "Contact Exchange", &format!("Saved {name}"));
            } else {
                wireless::send_cmd(wireless::WirelessCmd::XferDecision(false));
                state.status = alloc::string::String::from("Contact declined");
                show_toast(ui, "info", "Contact Exchange", "Contact declined");
            }
        }
    }
    // Unanswered incoming contact: decline after 30 s so the sender's
    // screen resolves instead of hanging until its own timeout.
    if let Some((_, at, _, _)) = &state.pending {
        if at.elapsed() >= Duration::from_secs(30) {
            state.pending = None;
            wireless::send_cmd(wireless::WirelessCmd::XferDecision(false));
            state.status = alloc::string::String::from("Missed a contact (no answer in 30 s)");
        }
    }
}

/// Evicts the stalest heard entry that is safe to drop (not claimed/favorite)
/// so a claimed or learned contact always fits the 128-row heard window.
/// Returns false when nothing is disposable.
fn evict_stalest_disposable(
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
) -> bool {
    let Some(idx) = heard_contacts
        .iter()
        .enumerate()
        .filter(|(_, (c, _, _))| !c.deleted && !c.claimed && !c.favorite)
        .min_by_key(|(_, (c, _, _))| c.last_seen_ts)
        .map(|(i, _)| i)
    else {
        return false;
    };
    println!(
        "admin: evicting stale contact '{}' from heard window",
        heard_contacts[idx].0.name
    );
    heard_contacts.remove(idx);
    true
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn persist_learned_contact(
    ui: &MetisMeshWindow,
    kv: &mut InternalFlash,
    admin: &admin::AdminState,
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    contact_store: &mut ContactStore,
    sd: &mut Option<sd::SdService>,
    sd_contact_archive: &mut history::SdAppendCursor,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
    pubkey: &[u8; 32],
    learned_name: Option<alloc::string::String>,
    learned_pos: Option<(i32, i32)>,
) {
    let pubkey = *pubkey;
    {
        let now = Instant::now();
                // Match like every other Admin path: exact key OR 8-byte prefix.
                // Exact-only matching missed prefix-only contacts (Discover adds),
                // pushed a duplicate row, and left the visible Node-XXXX in place.
                let matches = |c: &StoredContact| {
                    !c.deleted && (c.public_key == pubkey || c.public_key[..8] == pubkey[..8])
                };
                let mut stored = if let Some((c, _, _)) =
                    heard_contacts.iter().find(|(c, _, _)| matches(c))
                {
                    let mut s = c.clone();
                    s.public_key = pubkey; // upgrade prefix-only key to the full claim key
                    s
                } else {
                    StoredContact {
                        public_key: pubkey,
                        name: format!("Node-{:02X}{:02X}", pubkey[0], pubkey[1]),
                        role: node_role_to_u8(NodeRole::Repeater),
                        favorite: false,
                        saved: true,
                        claimed: admin.password(&pubkey).is_some(),
                        deleted: false,
                        rssi_dbm: 0,
                        snr_x10: 0,
                        hops: 0,
                        last_seen_ts: 0,
                        location_e6: None,
                    }
                };
                if let Some(name) = learned_name {
                    if !name.trim().is_empty() {
                        stored.name = name;
                    }
                }
                if let Some(pos) = learned_pos {
                    stored.location_e6 = Some(pos);
                }
                stored.claimed = stored.claimed || admin.password(&pubkey).is_some();
                if let Some(entry) = heard_contacts
                    .iter_mut()
                    .find(|(c, _, _)| matches(c))
                {
                    entry.0 = stored.clone();
                    entry.1 = stored_contact_to_item(&stored);
                } else if heard_contacts.len() < 128 || evict_stalest_disposable(heard_contacts) {
                    let item = stored_contact_to_item(&stored);
                    heard_contacts.push((stored.clone(), item, Some(now)));
                } else {
                    println!("admin: learned contact not added — heard window full of claimed/favorite rows");
                }
                match contact_store.upsert(kv, &stored) {
                    Ok(()) => println!(
                        "admin: learned '{}' for {:02x}{:02x}{:02x}{:02x}… persisted",
                        stored.name, pubkey[0], pubkey[1], pubkey[2], pubkey[3]
                    ),
                    Err(e) => println!("admin: learned contact flash write failed ({e:?})"),
                }
                if ui.get_save_to_sd() {
                    if let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) {
                        let _ = sd_contact_archive.append_contact(service, &stored);
                    }
                }
                sync_contacts_to_ui(
                    ui,
                    heard_contacts,
                    contacts_filter,
                    contacts_sort,
                    contacts_search,
                    contacts_page,
                );
                admin::sync_claimed_list(ui, heard_contacts, &admin.claims);
    }
}

fn pubkey_is_full(pk: &[u8; 32]) -> bool {
    pk[8..].iter().any(|&b| b != 0)
}

/// Resolves the full public key for a claim. `Some((pk, needs_add))` when claimable.
/// Prefers a Discover/advert full key over a prefix-only saved contact.
///
/// When only the 8-byte prefix is known (Discover RESP heard, no advert yet), the
/// claim cannot start — ECDH needs the full key. The prefix is then stored in
/// `pending_prefix` and the main loop opens the password prompt automatically
/// when the node's advert (which always carries the full key) arrives.
#[inline(never)]
fn begin_claim(
    ui: &MetisMeshWindow,
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    discover: &[DiscoverEntry],
    node_id: i32,
    pending_prefix: &mut Option<[u8; 8]>,
) -> Option<([u8; 32], bool)> {
    let known = heard
        .iter()
        .find(|(_, i, _)| i.node_id == node_id)
        .map(|(c, _, _)| c.public_key);
    let disc = discover.iter().find(|e| {
        e.id == node_id
            || known
                .as_ref()
                .is_some_and(|k| k[..8] == e.pubkey_prefix)
    });
    let full = disc
        .and_then(|e| e.full_pubkey)
        .or_else(|| known.filter(pubkey_is_full));
    match full {
        Some(pk) => Some((pk, known.is_none())),
        None => {
            let prefix = disc.map(|e| e.pubkey_prefix).or_else(|| {
                known.map(|k| {
                    let mut p = [0u8; 8];
                    p.copy_from_slice(&k[..8]);
                    p
                })
            });
            if let Some(p) = prefix {
                *pending_prefix = Some(p);
                println!(
                    "admin: claim deferred for {:02x}{:02x}{:02x}{:02x}… — waiting for advert (full key)",
                    p[0], p[1], p[2], p[3]
                );
            }
            show_toast(
                ui,
                "warn",
                "Claim",
                "Waiting for this node's advert — password prompt opens when heard.",
            );
            None
        }
    }
}

/// Finds a live contact by exact key or 8-byte prefix; upgrades prefix-only rows to `full_pk`.
fn find_contact_mut<'a>(
    heard: &'a mut [(StoredContact, ContactItem, Option<Instant>)],
    full_pk: &[u8; 32],
) -> Option<&'a mut (StoredContact, ContactItem, Option<Instant>)> {
    if let Some(i) = heard.iter().position(|(c, _, _)| c.public_key == *full_pk) {
        return heard.get_mut(i);
    }
    let i = heard
        .iter()
        .position(|(c, _, _)| c.public_key[..8] == full_pk[..8])?;
    let slot = heard.get_mut(i)?;
    slot.0.public_key = *full_pk;
    Some(slot)
}

/// Claims (`password = Some`) or unclaims (`None`) a node: updates the encrypted claim table,
/// the contact's `claimed` bit and flash. Returns the contact name.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn set_claim_state(
    admin: &mut admin::AdminState,
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    kv: &mut InternalFlash,
    rng: &mut Rng,
    heard: &mut [(StoredContact, ContactItem, Option<Instant>)],
    contact_store: &mut ContactStore,
    pk: &[u8; 32],
    password: Option<&str>,
) -> Result<alloc::string::String, &'static str> {
    let mut salt = [0u8; 1];
    rng.read(&mut salt);
    match password {
        Some(p) => {
            if find_contact_mut(heard, pk).is_none() {
                return Err("Contact no longer exists");
            }
            admin.set_claim(kv, identity, *pk, p, salt[0])?;
        }
        None => {
            // Forget/unclaim: match exact or prefix so prefix-only rows clear too.
            let matched_pk = heard
                .iter()
                .find(|(c, _, _)| c.public_key == *pk || c.public_key[..8] == pk[..8])
                .map(|(c, _, _)| c.public_key)
                .unwrap_or(*pk);
            admin.remove_claim(kv, identity, &matched_pk, salt[0])?;
            // Also drop any claim blob keyed by the caller pk if different.
            if matched_pk != *pk {
                let _ = admin.remove_claim(kv, identity, pk, salt[0].wrapping_add(1));
            }
            if admin.selected == Some(matched_pk) || admin.selected == Some(*pk) {
                admin.take_selected(ui);
                ui.set_admin_screen(0);
            }
        }
    }
    let contact = mark_claimed(heard, pk, password.is_some());
    if let Some(c) = &contact {
        let _ = contact_store.upsert(kv, c);
        println!(
            "admin: {} '{}' key={:02x}{:02x}{:02x}{:02x}…",
            if password.is_some() { "claimed" } else { "unclaimed" },
            c.name,
            c.public_key[0],
            c.public_key[1],
            c.public_key[2],
            c.public_key[3]
        );
    }
    Ok(contact.map(|c| c.name).unwrap_or_default())
}

#[inline(never)]
fn refresh_claim_views(
    ui: &MetisMeshWindow,
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    discover: &[DiscoverEntry],
    claims: &[metis_mesh_core::claim_store::ClaimEntry],
    info_node: Option<i32>,
    repeaters_only: bool,
    scanning: bool,
    countdown: i32,
) {
    sync_discover_to_ui(ui, discover, heard, repeaters_only, scanning, countdown);
    admin::sync_claimed_list(ui, heard, claims);
    if ui.get_device_info_open() {
        if let Some(id) = info_node {
            let from_discover = ui.get_active_app().as_str() == "market"
                && ui.get_market_active_app_id().as_str() == "discover";
            fill_device_info(ui, heard, discover, id, from_discover);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InfoAction {
    Add,
    Favorite,
    Claim,
    Unclaim,
}

/// Sets/clears the `claimed` bit on a live contact (and its UI row); returns the record to persist.
fn mark_claimed(
    heard: &mut [(StoredContact, ContactItem, Option<Instant>)],
    pk: &[u8; 32],
    claimed: bool,
) -> Option<StoredContact> {
    let slot = find_contact_mut(heard, pk)?;
    slot.0.claimed = claimed;
    slot.1.claimed = claimed;
    if claimed {
        slot.0.saved = true;
        slot.1.saved = true;
    }
    Some(slot.0.clone())
}

fn fmt_deg_e6(v: i32) -> alloc::string::String {
    let a = i64::from(v).abs();
    format!("{}{}.{:04}", if v < 0 { "-" } else { "" }, a / 1_000_000, (a % 1_000_000) / 100)
}

/// Fills the Device Info overlay from a saved contact or a live Discover hit.
#[inline(never)]
fn fill_device_info(
    ui: &MetisMeshWindow,
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    discover: &[DiscoverEntry],
    node_id: i32,
    from_discover: bool,
) -> bool {
    let key_hex = |pk: &[u8; 32]| {
        if pk[8..].iter().all(|&b| b == 0) {
            format!("{}...", bytes_to_hex_upper(&pk[..8]))
        } else {
            bytes_to_hex_upper(pk)
        }
    };
    if let Some((c, item, _)) = heard.iter().find(|(_, i, _)| i.node_id == node_id) {
        ui.set_device_info_name(item.name.clone());
        ui.set_device_info_role(item.kind_label.clone());
        ui.set_device_info_pubkey_short(SharedString::from(bytes_to_hex_upper(&c.public_key[..4]).as_str()));
        ui.set_device_info_pubkey_full(SharedString::from(key_hex(&c.public_key).as_str()));
        ui.set_device_info_rssi(item.rssi);
        ui.set_device_info_snr(item.snr.clone());
        let route = if c.hops == 0 {
            alloc::string::String::from("Direct")
        } else {
            format!("{} hops", c.hops)
        };
        ui.set_device_info_route(SharedString::from(route.as_str()));
        ui.set_device_info_last_seen(item.last_heard.clone());
        let location = match c.location_e6 {
            Some((la, lo)) => format!("{}, {}", fmt_deg_e6(la), fmt_deg_e6(lo)),
            None => alloc::string::String::from("No location"),
        };
        ui.set_device_info_location(SharedString::from(location.as_str()));
        ui.set_device_info_claimed(c.claimed);
        ui.set_device_info_favorite(c.favorite);
        ui.set_device_info_saved(c.saved);
        ui.set_device_info_avatar(item.avatar.clone());
        ui.set_device_info_accent(item.accent);
    } else if let Some(e) = discover.iter().find(|e| e.id == node_id) {
        let mut pk = [0u8; 32];
        match e.full_pubkey {
            Some(full) => pk = full,
            None => pk[..8].copy_from_slice(&e.pubkey_prefix),
        }
        let role = match e.role {
            1 => "Repeater",
            2 => "Room",
            3 => "Sensor",
            _ => "Companion",
        };
        ui.set_device_info_name(SharedString::from(e.name.as_str()));
        ui.set_device_info_role(SharedString::from(role));
        ui.set_device_info_pubkey_short(SharedString::from(bytes_to_hex_upper(&pk[..4]).as_str()));
        ui.set_device_info_pubkey_full(SharedString::from(key_hex(&pk).as_str()));
        ui.set_device_info_rssi(i32::from(e.rssi_dbm));
        ui.set_device_info_snr(format_snr_x10(e.local_snr_x10));
        ui.set_device_info_route(SharedString::from("Direct"));
        ui.set_device_info_last_seen(SharedString::from(
            format!("{}s ago", e.seen_at.elapsed().as_secs()).as_str(),
        ));
        ui.set_device_info_location(SharedString::from("No location"));
        ui.set_device_info_claimed(false);
        ui.set_device_info_favorite(false);
        ui.set_device_info_saved(false);
        ui.set_device_info_avatar(SharedString::from(avatar_glyph(&e.name).as_str()));
        ui.set_device_info_accent(rgb_color_u32(accent_rgb(node_id as u32)));
    } else {
        return false;
    }
    ui.set_device_info_from_discover(from_discover);
    true
}

fn stored_contact_to_item(c: &StoredContact) -> ContactItem {
    let (kind_label, kind_index) = match c.role {
        1 => ("Repeater", 1),
        2 => ("Room", 2),
        _ => ("Companion", 0),
    };
    let (has_gps, lat, lon) = match c.location_e6 {
        Some((la, lo)) => (true, la as f32 / 1_000_000.0, lo as f32 / 1_000_000.0),
        None => (false, 0.0, 0.0),
    };
    let node_id = c.node_id();
    let snr = if c.rssi_dbm == 0 && c.snr_x10 == 0 {
        SharedString::from("--")
    } else {
        format_snr_x10(c.snr_x10)
    };
    ContactItem {
        node_id,
        name: SharedString::from(c.name.as_str()),
        avatar: SharedString::from(avatar_glyph(&c.name).as_str()),
        accent: rgb_color_u32(accent_rgb(node_id as u32)),
        kind_label: SharedString::from(kind_label),
        kind_index,
        favorite: c.favorite,
        saved: c.saved,
        claimed: c.claimed,
        rssi: i32::from(c.rssi_dbm),
        snr,
        hops: i32::from(c.hops),
        last_heard: SharedString::from(if c.rssi_dbm == 0 { "saved" } else { "heard" }),
        has_gps,
        lat,
        lon,
    }
}

/// Filters, sorts, paginates (`CONTACTS_PAGE_SIZE` rows/page), and pushes contacts to Slint.
const CONTACTS_PAGE_SIZE: usize = 16;

fn sync_contacts_to_ui(
    ui: &MetisMeshWindow,
    heard_contacts: &[(StoredContact, ContactItem, Option<Instant>)],
    filter_idx: i32,
    sort_idx: i32,
    search_query: &str,
    page: &mut usize,
) {
    let q_lower = search_query.trim().to_ascii_lowercase();
    let mut matching: alloc::vec::Vec<usize> = heard_contacts
        .iter()
        .enumerate()
        .filter(|(_, (c, _, _))| {
            let cat_ok = match filter_idx {
                1 => c.role == 1,                 // Repeaters
                2 => c.role == 0,                 // Companions
                3 => c.role == 2,                 // Rooms
                4 => c.favorite,                  // Favorites
                5 => c.location_e6.is_some(),     // Has Location
                6 => c.hops == 0,                 // Direct 0-Hop
                _ => true,                        // All
            };
            if !cat_ok {
                return false;
            }
            if q_lower.is_empty() {
                true
            } else {
                c.name.to_ascii_lowercase().contains(&q_lower)
            }
        })
        .map(|(i, _)| i)
        .collect();

    matching.sort_by(|&a, &b| {
        let ca = &heard_contacts[a].0;
        let cb = &heard_contacts[b].0;
        match sort_idx {
            1 | 2 => cb.last_seen_ts.cmp(&ca.last_seen_ts), // Recently Heard / Recent Msg
            3 => cb.rssi_dbm.cmp(&ca.rssi_dbm).then_with(|| ca.hops.cmp(&cb.hops)), // Strongest/Nearest
            4 => ca.hops.cmp(&cb.hops).then_with(|| cb.rssi_dbm.cmp(&ca.rssi_dbm)), // Fewest Hops
            _ => ca
                .name
                .to_ascii_lowercase()
                .cmp(&cb.name.to_ascii_lowercase()), // Name A-Z
        }
    });

    let total = matching.len();
    let page_count = ((total + CONTACTS_PAGE_SIZE - 1) / CONTACTS_PAGE_SIZE).max(1);
    if *page >= page_count {
        *page = page_count - 1;
    }
    let start = *page * CONTACTS_PAGE_SIZE;
    let end = (start + CONTACTS_PAGE_SIZE).min(total);
    let page_items: alloc::vec::Vec<ContactItem> = matching[start..end]
        .iter()
        .map(|&idx| heard_contacts[idx].1.clone())
        .collect();

    ui.set_total_contacts(total as i32);
    ui.set_contacts_page_index(*page as i32);
    ui.set_contacts_page_count(page_count as i32);
    ui.set_contacts(ModelRc::new(VecModel::from(page_items)));
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn handle_discover_add_or_fav(
    ui: &MetisMeshWindow,
    node_id: i32,
    toggle_fav: bool,
    discover_results: &[DiscoverEntry],
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    contact_store: &mut ContactStore,
    kv: &mut InternalFlash,
    sd: &mut Option<sd::SdService>,
    sd_contact_archive: &mut history::SdAppendCursor,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
    discover_repeaters_only: bool,
    discover_scanning: bool,
    discover_countdown: i32,
) {
    let outcome = if let Some(slot) =
        heard_contacts.iter_mut().find(|(_, item, _)| item.node_id == node_id)
    {
        if toggle_fav {
            let next_fav = !slot.0.favorite;
            slot.0.favorite = next_fav;
            if next_fav {
                slot.0.saved = true;
                slot.1.saved = true;
            }
            slot.1.favorite = next_fav;
            let _ = contact_store.upsert(kv, &slot.0);
            if ui.get_save_to_sd() {
                if let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) {
                    let _ = sd_contact_archive.append_contact(service, &slot.0);
                }
            }
            Some((
                if next_fav { "success" } else { "info" },
                if next_fav { "Favorited" } else { "Unfavorited" },
                slot.0.name.clone(),
            ))
        } else {
            slot.0.saved = true;
            slot.1.saved = true;
            let _ = contact_store.upsert(kv, &slot.0);
            if ui.get_save_to_sd() {
                if let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) {
                    let _ = sd_contact_archive.append_contact(service, &slot.0);
                }
            }
            Some(("success", "Contact Saved", slot.0.name.clone()))
        }
    } else if let Some(entry) = discover_results.iter().find(|e| e.id == node_id) {
        let mut pk = [0u8; 32];
        if let Some(full) = entry.full_pubkey {
            pk = full;
        } else {
            pk[..8].copy_from_slice(&entry.pubkey_prefix);
        }
        let stored = StoredContact {
            public_key: pk,
            name: entry.name.clone(),
            role: entry.role,
            favorite: toggle_fav,
            saved: true,
            claimed: false,
            deleted: false,
            rssi_dbm: entry.rssi_dbm,
            snr_x10: entry.local_snr_x10,
            hops: 0,
            last_seen_ts: (entry.seen_at.as_secs() & 0xFFFF_FFFF) as u32,
            location_e6: None,
        };
        let item = stored_contact_to_item(&stored);
        let name = stored.name.clone();
        let _ = contact_store.upsert(kv, &stored);
        if ui.get_save_to_sd() {
            if let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) {
                let _ = sd_contact_archive.append_contact(service, &stored);
            }
        }
        heard_contacts.push((stored, item, Some(entry.seen_at)));
        Some((
            "success",
            if toggle_fav { "Favorited" } else { "Contact Saved" },
            name,
        ))
    } else {
        None
    };

    if let Some((kind, title, body)) = outcome {
        sync_contacts_to_ui(
            ui,
            heard_contacts,
            contacts_filter,
            contacts_sort,
            contacts_search,
            contacts_page,
        );
        sync_discover_to_ui(
            ui,
            discover_results,
            heard_contacts,
            discover_repeaters_only,
            discover_scanning,
            discover_countdown,
        );
        show_toast(ui, kind, title, &body);
    }
}

/// Runs one queued Metis Market action: builds the live `HostTelemetry`
/// snapshot, lets `apps::handle_action` drive the runtime, then drains the
/// intents the running `.mapp` raised. Out-of-line so the telemetry format
/// machinery stays out of the main task's literal pool (Xtensa L32R range).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn run_market_action(
    action: apps::MarketAction,
    ui: &MetisMeshWindow,
    market_rt: &mut apps::MarketRuntime,
    flash_fs: &mut flash_fs::FlashFs,
    sd: &mut Option<sd::SdService>,
    latest_gps_fix: Option<GpsFix>,
    latest_skyplot: &Option<metis_mesh_core::gps::GpsSkyplot>,
    smoothed_rssi_dbm: Option<i16>,
    smoothed_snr_x10: Option<i16>,
    public_messages: &Rc<RefCell<alloc::vec::Vec<MessageItem>>>,
    transfer_state: &TransferState,
    transfer_events: &TransferEvents,
    heard_nodes: &[([u8; 32], NodeRole)],
    tx_flood_total: i32,
    tx_direct_total: i32,
    rx_flood_total: i32,
    rx_direct_total: i32,
    pending_signal_probe: &Cell<bool>,
    pending_advert: &Rc<RefCell<Option<alloc::string::String>>>,
    launcher_apps: &Rc<RefCell<alloc::vec::Vec<metis_mesh_ui::AppShortcut>>>,
    spec_state: &mut metis_mesh_core::spectrum::SpectrumState,
    spec_open: bool,
    spec_scanning: &mut bool,
    spec_width: &mut u8,
    spec_view: &mut u8,
    spec_center_hz: &mut u32,
    spec_pos: &mut usize,
    spec_err_logged: &mut bool,
    active_radio_cfg: RadioConfig,
    radio: &mut Option<Sx1262Radio>,
    airtime: &radio::AirtimeTracker,
) {
    let pk_full = ui.get_public_key();
    let pk_short = if pk_full.len() >= 8 {
        alloc::string::String::from(&pk_full.as_str()[..8])
    } else {
        alloc::string::String::from(pk_full.as_str())
    };
    let fix = latest_gps_fix;
    let (gps_fix_type, gps_hdop_str, gps_lat_str, gps_lon_str, gps_alt_str, gps_speed_str, gps_heading_str) =
        if let Some(f) = fix.filter(|f| f.has_fix) {
            let hdop_x10 = (f.hdop * 10.0) as i32;
            let lat_hemi = if f.lat_deg >= 0.0 { "N" } else { "S" };
            let lon_hemi = if f.lon_deg >= 0.0 { "E" } else { "W" };
            let lat_e4 = (f.lat_deg.abs() * 10_000.0) as u32;
            let lon_e4 = (f.lon_deg.abs() * 10_000.0) as u32;
            let spd_x10 = (f.speed_kmh * 10.0) as i32;
            (
                alloc::string::String::from(if f.fix_quality >= 2 { "DGPS Fix" } else { "3D Fix" }),
                format!("{}.{}", hdop_x10 / 10, (hdop_x10 % 10).abs()),
                format!("{}.{:04}° {}", lat_e4 / 10_000, lat_e4 % 10_000, lat_hemi),
                format!("{}.{:04}° {}", lon_e4 / 10_000, lon_e4 % 10_000, lon_hemi),
                format!("{} m", f.altitude_m as i32),
                format!("{}.{} km/h", spd_x10 / 10, (spd_x10 % 10).abs()),
                format!("{:03}°", (f.course_deg as i32).rem_euclid(360)),
            )
        } else {
            (
                alloc::string::String::from("Searching..."),
                alloc::string::String::from("--"),
                alloc::string::String::from("--"),
                alloc::string::String::from("--"),
                alloc::string::String::from("--"),
                alloc::string::String::from("--"),
                alloc::string::String::from("--"),
            )
        };
    let gps_sky_summary = apps::sync_skyplot_to_ui(ui, latest_skyplot.as_ref());
    let (lora_spectrum_path, _, _, _) = apps::build_spectrum_svg(spec_state.bins());
    let lora_peak_dbm = i32::from(spec_state.peak().0);
    let lora_noise_floor_dbm = i32::from(spec_state.floor_dbm());
    let lora_busy_pct = spec_state.busy_pct();
    let (spec_status, spec_peak_str, spec_axis_l, spec_axis_c, spec_axis_r) =
        apps::spectrum_telemetry_strings(spec_state, spec_open, *spec_scanning);
    let (
        air_high_load,
        air_has_errors,
        air_avg_str,
        air_peak_str,
        air_tx_str,
        air_rx_str,
        air_budget_str,
        air_budget_tx_str,
        air_budget_rx_str,
        air_budget_err_str,
        air_status_str,
        air_split_str,
        air_graph_path,
    ) = format_airtime_telemetry(airtime);
    let mut host = apps::HostTelemetry {
        node_name: alloc::string::String::from(ui.get_node_name().as_str()),
        pubkey_short: pk_short,
        lora_freq: alloc::string::String::from(ui.get_lora_preset().as_str()),
        lora_rssi: i32::from(smoothed_rssi_dbm.unwrap_or(-116)),
        lora_snr_x10: i32::from(smoothed_snr_x10.unwrap_or(0)),
        lora_noise_floor_dbm,
        lora_peak_dbm,
        lora_busy_pct,
        lora_spectrum_path,
        battery_pct: ui.get_battery_pct(),
        battery_mv: ui.get_battery_resting_mv(),
        uptime_secs: Instant::now().as_secs() as i32,
        contacts_count: slint::Model::row_count(&ui.get_contacts()) as i32,
        messages_count: public_messages.borrow().len() as i32,
        gps_has_fix: fix.is_some_and(|f| f.has_fix),
        gps_sats: fix.map_or(0, |f| i32::from(f.satellites)),
        gps_lat_e6: fix.map_or(0, |f| (f.lat_deg * 1_000_000.0) as i32),
        gps_lon_e6: fix.map_or(0, |f| (f.lon_deg * 1_000_000.0) as i32),
        gps_fix_type,
        gps_hdop_str,
        gps_lat_str,
        gps_lon_str,
        gps_alt_str,
        gps_speed_str,
        gps_heading_str,
        gps_sky_summary,
        requested_advert: false,
        xfer_status: transfer_state.status.clone(),
        xfer_peers: transfer_state
            .peers
            .iter()
            .take(6)
            .map(|p| {
                (
                    if p.name.trim().is_empty() {
                        alloc::string::String::from("Metis T-Deck")
                    } else {
                        p.name.clone()
                    },
                    format!("{} dBm", p.rssi),
                )
            })
            .collect(),
        xfer_countdown: transfer_state.countdown,
        xfer_bt_on: ui.get_bt_on(),
        xfer_has_incoming: transfer_state.pending.is_some(),
        xfer_incoming_name: transfer_state.incoming_name.clone(),
        xfer_incoming_detail: transfer_state.incoming_detail.clone(),
        xfer_scan: false,
        xfer_send_to: None,
        xfer_decide: None,
        xfer_enable_bt: false,
        xfer_mode_send: None,
        sig_bars: ui.get_signal_bars(),
        sig_snr_str: alloc::string::String::from(ui.get_snr_str().as_str()),
        sig_heard: heard_nodes.len() as i32,
        sig_sent_flood: tx_flood_total,
        sig_sent_direct: tx_direct_total,
        sig_recv_flood: rx_flood_total,
        sig_recv_direct: rx_direct_total,
        sig_auto_discover: ui.get_signal_auto_discover(),
        sig_poll_mins: match ui.get_signal_poll_interval().as_str() {
            "1 min" => 1,
            "15 min" => 15,
            "30 min" => 30,
            _ => 5,
        },
        sig_probe: false,
        sig_set_auto: None,
        sig_set_poll: None,
        spec_scanning: *spec_scanning,
        spec_width: i32::from(*spec_width),
        spec_view: i32::from(*spec_view),
        spec_status,
        spec_peak_str,
        spec_axis_l,
        spec_axis_c,
        spec_axis_r,
        spec_waterfall_img: if spec_open {
            Some(apps::render_spectrum_image(spec_state, *spec_center_hz))
        } else {
            None
        },
        spec_scan_toggle: false,
        spec_set_width: None,
        spec_set_view: None,
        air_high_load,
        air_has_errors,
        air_avg_str,
        air_peak_str,
        air_tx_str,
        air_rx_str,
        air_budget_str,
        air_budget_tx_str,
        air_budget_rx_str,
        air_budget_err_str,
        air_status_str,
        air_split_str,
        air_graph_path,
        last_error: 0,
        last_error_str: alloc::string::String::new(),
        store_kv: alloc::vec::Vec::new(),
        store_put: None,
        store_del: None,
        log_path: alloc::string::String::new(),
        log_lines: 0,
        log_open: None,
        log_append: None,
        log_close: false,
        disc_count: 0,
        disc_scanning: ui.get_discover_scanning(),
        disc_secs_left: ui.get_discover_refresh_secs(),
        disc_rssi: alloc::vec::Vec::new(),
        disc_snr_x10: alloc::vec::Vec::new(),
        disc_role: alloc::vec::Vec::new(),
        disc_favorite: alloc::vec::Vec::new(),
        disc_saved: alloc::vec::Vec::new(),
        disc_name: alloc::vec::Vec::new(),
        disc_route: alloc::vec::Vec::new(),
        disc_pubkey8: alloc::vec::Vec::new(),
        disc_role_label: alloc::vec::Vec::new(),
        disc_scan_now: false,
        disc_set_filter: None,
        advert_mode_zero_hop: None,
        gps_alt_m: fix.filter(|f| f.has_fix).map_or(0, |f| f.altitude_m as i32),
        gps_speed_x10: fix
            .filter(|f| f.has_fix)
            .map_or(0, |f| (f.speed_kmh * 10.0) as i32),
        gps_heading_deg: fix
            .filter(|f| f.has_fix)
            .map_or(-1, |f| (f.course_deg as i32).rem_euclid(360)),
    };
    // Snapshot Discover list from the UI model (same rows as DiscoverView).
    {
        let model = ui.get_discovered_nodes();
        let n = slint::Model::row_count(&model);
        host.disc_count = n as i32;
        for i in 0..n {
            if let Some(node) = slint::Model::row_data(&model, i) {
                host.disc_rssi.push(node.rssi_dbm);
                host.disc_snr_x10.push(0);
                let role = match node.role.as_str() {
                    "Repeater" => 1,
                    "Room" => 2,
                    _ => 0,
                };
                host.disc_role.push(role);
                host.disc_favorite.push(i32::from(node.favorite));
                host.disc_saved.push(i32::from(node.saved));
                host.disc_name.push(alloc::string::String::from(node.name.as_str()));
                host.disc_route.push(alloc::string::String::from(node.route.as_str()));
                host.disc_pubkey8
                    .push(alloc::string::String::from(node.pubkey_short.as_str()));
                host.disc_role_label
                    .push(alloc::string::String::from(node.role.as_str()));
            }
        }
    }
    let (rescanned, want_advert) =
        apps::handle_action(market_rt, action, ui, flash_fs, sd.as_mut(), &mut host);
    // Residual drain for any leftover intents (Launch/AppEvent already drained).
    if !market_rt.app_store_id.is_empty() {
        let save_to_sd = ui.get_save_to_sd();
        let app_id = market_rt.app_store_id.clone();
        apps::drain_v2_local_intents(&mut host, &app_id, flash_fs, sd.as_mut(), save_to_sd);
    }
    // Drain Contact Exchange intents raised by the running `.mapp`.
    if host.xfer_scan {
        transfer_events.scan.set(true);
    }
    if let Some(idx) = host.xfer_send_to {
        transfer_events.send_to.set(Some(idx));
    }
    if let Some(ok) = host.xfer_decide {
        transfer_events.decide.set(Some(ok));
    }
    if host.xfer_enable_bt {
        transfer_events.enable_bt.set(true);
    }
    if let Some(send) = host.xfer_mode_send {
        transfer_events.mode.set(Some(send));
    }
    // Drain Signal & Traffic intents raised by the running `.mapp`
    // (written back through the Settings bridge props, so the normal
    // debounced settings save persists them).
    if host.sig_probe {
        pending_signal_probe.set(true);
    }
    if let Some(on) = host.sig_set_auto {
        ui.set_signal_auto_discover(on);
    }
    if let Some(mins) = host.sig_set_poll {
        ui.set_signal_poll_interval(SharedString::from(match mins {
            1 => "1 min",
            15 => "15 min",
            30 => "30 min",
            _ => "5 min",
        }));
    }
    // Drain swept-spectrum intents raised by the running `.mapp`.
    spectrum_drain_intents(
        &host,
        spec_state,
        spec_open,
        spec_scanning,
        spec_width,
        spec_view,
        spec_center_hz,
        spec_pos,
        spec_err_logged,
        active_radio_cfg,
        radio,
    );
    if rescanned {
        apps::sync_drawer_apps(ui, launcher_apps, &market_rt.installed);
        publish_flash_usage(ui, flash_fs);
    }
    if host.disc_scan_now {
        // Reuse the same pending flag as the Discover host shell / Signal probe path.
        // `pending_discover_scan` is wired in the main loop; set via UI callback cell when present.
        ui.invoke_discover_scan_now();
    }
    if let Some(ro) = host.disc_set_filter {
        ui.set_discover_repeaters_only(ro);
    }
    if want_advert {
        let mode = if host.advert_mode_zero_hop == Some(true) {
            "zero_hop"
        } else {
            "flood"
        };
        *pending_advert.borrow_mut() = Some(alloc::string::String::from(mode));
    }
}

/// Per-frame spectrum engine step: handles app open/close edges (borrow /
/// restore the radio) and sweeps a few bins. Returns `true` while the sweep
/// owns the radio (mesh RX/TX must yield). Kept `#[inline(never)]` so its
/// literals stay out of the main task's literal pool.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn spectrum_step(
    state: &mut metis_mesh_core::spectrum::SpectrumState,
    open: &mut bool,
    scanning: &mut bool,
    width: u8,
    view: u8,
    center_hz: &mut u32,
    pos: &mut usize,
    err_logged: &mut bool,
    running: bool,
    cfg: RadioConfig,
    radio: &mut Option<Sx1262Radio>,
) -> bool {
    use metis_mesh_core::spectrum::{span_range, SPEC_BINS};
    if running && !*open {
        *open = true;
        *center_hz = cfg.freq_hz;
        let (lo, hi) = span_range(width, view, *center_hz);
        state.set_span(lo, hi);
        *pos = 0;
        *err_logged = false;
        if let Some(r) = radio.as_mut() {
            match r.spectrum_prepare() {
                Ok(()) => *scanning = true,
                Err(e) => println!("Metis Mesh OS: spectrum prepare failed ({e:?})"),
            }
        }
    } else if !running && *open {
        *open = false;
        if *scanning {
            *scanning = false;
            spectrum_restore(radio, cfg);
        }
    }
    if *open && *scanning {
        if let Some(r) = radio.as_mut() {
            // A few bins per frame (~3 ms each) keeps the UI responsive.
            for _ in 0..6 {
                let f = state.bin_freq_hz(*pos);
                match r.spectrum_measure(f) {
                    Ok(v) if v > -200 => state.record_bin(*pos, v),
                    Ok(_) => {}
                    Err(e) => {
                        if !*err_logged {
                            *err_logged = true;
                            println!("Metis Mesh OS: spectrum measure failed ({e:?})");
                        }
                    }
                }
                *pos += 1;
                if *pos >= SPEC_BINS {
                    *pos = 0;
                    state.complete_sweep();
                }
            }
        }
    }
    *open && *scanning
}

/// Hands the radio back to the mesh after a spectrum scan.
#[inline(never)]
fn spectrum_restore(radio: &mut Option<Sx1262Radio>, cfg: RadioConfig) {
    if let Some(r) = radio.as_mut() {
        let restored = match r.apply_config(cfg) {
            Ok(()) => r.start_rx(),
            Err(e) => Err(e),
        };
        if let Err(e) = restored {
            println!("Metis Mesh OS: spectrum restore failed ({e:?})");
        }
    }
}

/// Applies Start/Stop + span intents raised by the Spectrum `.mapp`.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn spectrum_drain_intents(
    host: &apps::HostTelemetry,
    state: &mut metis_mesh_core::spectrum::SpectrumState,
    open: bool,
    scanning: &mut bool,
    width: &mut u8,
    view: &mut u8,
    center_hz: &mut u32,
    pos: &mut usize,
    err_logged: &mut bool,
    cfg: RadioConfig,
    radio: &mut Option<Sx1262Radio>,
) {
    use metis_mesh_core::spectrum::span_range;
    // Re-aims the sweep at the current width/view around the active channel.
    fn retarget(
        state: &mut metis_mesh_core::spectrum::SpectrumState,
        width: u8,
        view: u8,
        center_hz: &mut u32,
        pos: &mut usize,
        cfg: RadioConfig,
    ) {
        *center_hz = cfg.freq_hz;
        let (lo, hi) = span_range(width, view, *center_hz);
        state.set_span(lo, hi);
        *pos = 0;
    }
    if host.spec_scan_toggle {
        if *scanning {
            *scanning = false;
            spectrum_restore(radio, cfg);
        } else if open {
            retarget(state, *width, *view, center_hz, pos, cfg);
            *err_logged = false;
            if let Some(r) = radio.as_mut() {
                match r.spectrum_prepare() {
                    Ok(()) => *scanning = true,
                    Err(e) => println!("Metis Mesh OS: spectrum prepare failed ({e:?})"),
                }
            }
        }
    }
    if let Some(w) = host.spec_set_width {
        let w = w.clamp(0, 3) as u8;
        if open && w != *width {
            *width = w;
            retarget(state, w, *view, center_hz, pos, cfg);
        } else {
            *width = w;
        }
    }
    if let Some(v) = host.spec_set_view {
        let v = v.clamp(0, 1) as u8;
        if open && v != *view {
            *view = v;
            retarget(state, *width, v, center_hz, pos, cfg);
        } else {
            *view = v;
        }
    }
}

/// Formats a Hz frequency as MHz with up to 3 decimals, trailing zeros
/// trimmed (`902`, `910.525`, `914.938`) for spectrum axis labels.
fn fmt_mhz(hz: u32) -> alloc::string::String {
    let raw = format!("{:.3}", hz as f64 / 1_000_000.0);
    let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
    alloc::string::String::from(trimmed)
}

fn send_discover_req<const N: usize>(
    ui: &MetisMeshWindow,
    radio: &mut Option<Sx1262Radio>,
    dedup: &mut DedupCache<N>,
    tx_direct_total: &mut i32,
    airtime: &mut radio::AirtimeTracker,
    discover_scan_tag: &mut u32,
    discover_results: &[DiscoverEntry],
    heard_contacts: &[(StoredContact, ContactItem, Option<Instant>)],
    discover_repeaters_only: bool,
    discover_countdown: i32,
    reuse_tag: bool,
) {
    // Mid-scan re-probes reuse the tag so late replies to the first probe still count.
    if !reuse_tag {
        let ticks = Instant::now().as_micros() as u32;
        *discover_scan_tag = discover_scan_tag
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223)
            ^ ticks
            ^ 0x5A3C_91E7;
        if *discover_scan_tag == 0 {
            *discover_scan_tag = 0x1357_9BDF;
        }
    }
    sync_discover_to_ui(
        ui,
        discover_results,
        heard_contacts,
        discover_repeaters_only,
        true,
        discover_countdown,
    );

    let req = NodeDiscoverReq {
        prefix_only: false,
        type_filter: if discover_repeaters_only {
            DISCOVER_TYPE_REPEATER
        } else {
            DISCOVER_TYPE_ALL
        },
        tag: *discover_scan_tag,
        since: None,
    };
    let pkt = Packet::new(RouteType::Direct, PayloadType::Control, req.encode());
    match (radio.as_mut(), pkt.encode()) {
        (Some(r), Ok(wire)) => match r.transmit(&wire) {
            Ok(()) => {
                dedup.check_and_insert(pkt.dedup_hash());
                *tx_direct_total += 1;
                airtime.note_tx(r.config().estimate_airtime_ms(wire.len()));
                println!(
                    "Metis Mesh OS: TX NODE_DISCOVER_REQ tag=0x{:08x} filter=0x{:02x} ({} B)",
                    *discover_scan_tag,
                    req.type_filter,
                    wire.len()
                );
                if !reuse_tag {
                    show_toast(
                        ui,
                        "info",
                        "Discover",
                        if discover_repeaters_only {
                            "Scanning nearby repeaters..."
                        } else {
                            "Scanning nearby nodes..."
                        },
                    );
                }
            }
            Err(e) => {
                airtime.note_err();
                println!("Metis Mesh OS: NODE_DISCOVER_REQ TX failed: {:?}", e);
                show_toast(ui, "error", "Discover", "LoRa TX failed");
            }
        },
        _ => {
            show_toast(ui, "error", "Discover", "LoRa radio unavailable");
        }
    }
}

/// True for Discover fallback labels like `Node-AD412ECC` (no Advert name yet).
fn is_placeholder_node_name(name: &str) -> bool {
    let rest = match name.strip_prefix("Node-") {
        Some(r) if !r.is_empty() => r,
        _ => return false,
    };
    rest.len() <= 16 && rest.chars().all(|c| c.is_ascii_hexdigit())
}

/// Best known display name for a pubkey prefix / full key from contacts (skip placeholders).
fn resolve_contact_name(
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    prefix: &[u8; 8],
    full: Option<&[u8; 32]>,
) -> Option<alloc::string::String> {
    heard
        .iter()
        .find(|(c, _, _)| {
            !c.deleted
                && (full.is_some_and(|pk| c.public_key == *pk)
                    || c.public_key[..8] == *prefix)
        })
        .map(|(c, _, _)| c.name.clone())
        .filter(|n| !n.is_empty() && !is_placeholder_node_name(n))
}

/// One live result from an active `NODE_DISCOVER_REQ` scan (or zero-hop `Advert` heard during scan).
struct DiscoverEntry {
    id: i32,
    pubkey_prefix: [u8; 8],
    full_pubkey: Option<[u8; 32]>,
    name: alloc::string::String,
    role: u8,
    rssi_dbm: i16,
    local_snr_x10: i16,
    remote_snr_db: Option<i32>,
    seen_at: Instant,
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn handle_discover_control_rx(
    ui: &MetisMeshWindow,
    payload: &[u8],
    discover_scan_tag: u32,
    rssi_dbm: i16,
    snr_x10: i16,
    discover_results: &mut alloc::vec::Vec<DiscoverEntry>,
    heard_contacts: &[(StoredContact, ContactItem, Option<Instant>)],
    discover_repeaters_only: bool,
    discover_countdown: i32,
) {
    if let Some(resp) = NodeDiscoverResp::decode(payload) {
        if resp.tag == discover_scan_tag && resp.pubkey.len() >= 8 {
            let mut prefix = [0u8; 8];
            prefix.copy_from_slice(&resp.pubkey[..8]);
            let full_pk = if resp.pubkey.len() >= 32 {
                let mut full = [0u8; 32];
                full.copy_from_slice(&resp.pubkey[..32]);
                Some(full)
            } else {
                None
            };
            let role_u8 = match resp.node_type {
                2 => 1, // Repeater
                3 => 2, // Room
                4 => 3, // Sensor
                _ => 0, // Companion / Chat
            };
            // RESP wire format has no name — prefer a known contact / prior Advert name.
            let known_name = resolve_contact_name(heard_contacts, &prefix, full_pk.as_ref());
            upsert_discover_entry(
                discover_results,
                prefix,
                full_pk,
                known_name,
                role_u8,
                rssi_dbm,
                snr_x10,
                Some(resp.remote_snr_db()),
                Instant::now(),
            );
            sync_discover_to_ui(
                ui,
                discover_results,
                heard_contacts,
                discover_repeaters_only,
                true,
                discover_countdown,
            );
            println!(
                "Metis Mesh OS: RX NODE_DISCOVER_RESP type={} rssi={} remote_snr={}dB key={:02x}{:02x}{:02x}{:02x}",
                resp.node_type,
                rssi_dbm,
                resp.remote_snr_db(),
                prefix[0], prefix[1], prefix[2], prefix[3]
            );
        }
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn upsert_discover_entry(
    results: &mut alloc::vec::Vec<DiscoverEntry>,
    pubkey_prefix: [u8; 8],
    full_pubkey: Option<[u8; 32]>,
    name_opt: Option<alloc::string::String>,
    role: u8,
    rssi_dbm: i16,
    local_snr_x10: i16,
    remote_snr_db: Option<i32>,
    seen_at: Instant,
) {
    if let Some(existing) = results.iter_mut().find(|e| e.pubkey_prefix == pubkey_prefix) {
        if full_pubkey.is_some() {
            existing.full_pubkey = full_pubkey;
        }
        if let Some(n) = name_opt {
            if !n.is_empty() {
                existing.name = n;
            }
        }
        existing.role = role;
        existing.rssi_dbm = rssi_dbm;
        existing.local_snr_x10 = local_snr_x10;
        if remote_snr_db.is_some() {
            existing.remote_snr_db = remote_snr_db;
        }
        existing.seen_at = seen_at;
        return;
    }
    let id = i32::from_le_bytes([
        pubkey_prefix[0],
        pubkey_prefix[1],
        pubkey_prefix[2],
        pubkey_prefix[3] & 0x7F,
    ])
    .max(1);
    let fallback_name = format!(
        "Node-{:02X}{:02X}{:02X}{:02X}",
        pubkey_prefix[0], pubkey_prefix[1], pubkey_prefix[2], pubkey_prefix[3]
    );
    results.push(DiscoverEntry {
        id,
        pubkey_prefix,
        full_pubkey,
        name: name_opt.filter(|s| !s.is_empty()).unwrap_or(fallback_name),
        role,
        rssi_dbm,
        local_snr_x10,
        remote_snr_db,
        seen_at,
    });
}

/// Pushes active scan results (empty until Scan Now) into `DiscoverView`, strongest RSSI first.
#[inline(never)]
fn sync_discover_to_ui(
    ui: &MetisMeshWindow,
    discover_results: &[DiscoverEntry],
    heard_contacts: &[(StoredContact, ContactItem, Option<Instant>)],
    repeaters_only: bool,
    scanning: bool,
    countdown: i32,
) {
    let mut rows: alloc::vec::Vec<DiscoveredNode> = discover_results
        .iter()
        .filter(|e| !repeaters_only || e.role == 1)
        .map(|e| {
            let known = heard_contacts
                .iter()
                .find(|(c, _, _)| c.public_key[..8] == e.pubkey_prefix);
            let role_str = match e.role {
                1 => "Repeater",
                2 => "Room",
                3 => "Sensor",
                _ => "Companion",
            };
            let display_name = known
                .map(|(c, _, _)| c.name.as_str())
                .filter(|s| !s.is_empty() && !is_placeholder_node_name(s))
                .unwrap_or(e.name.as_str());
            let initials: alloc::string::String = display_name
                .chars()
                .filter(|ch| ch.is_alphanumeric())
                .take(2)
                .collect::<alloc::string::String>()
                .to_uppercase();
            let avatar = if initials.is_empty() {
                SharedString::from("??")
            } else {
                SharedString::from(initials.as_str())
            };
            let accent = known
                .map(|(_, item, _)| item.accent)
                .unwrap_or_else(|| {
                    if e.role == 1 {
                        slint::Color::from_rgb_u8(52, 211, 153)
                    } else {
                        slint::Color::from_rgb_u8(56, 189, 248)
                    }
                });
            let route = if let Some(rsnr) = e.remote_snr_db {
                SharedString::from(format!("Direct · SNR {}dB", rsnr).as_str())
            } else {
                SharedString::from("Direct")
            };
            let seen_secs = e.seen_at.elapsed().as_secs().min(i32::MAX as u64) as i32;
            DiscoveredNode {
                id: known.map(|(_, item, _)| item.node_id).unwrap_or(e.id),
                name: SharedString::from(display_name),
                avatar,
                accent,
                rssi_dbm: i32::from(e.rssi_dbm),
                distance: SharedString::new(),
                route,
                role: SharedString::from(role_str),
                seen_secs,
                saved: known.map(|(c, _, _)| c.saved).unwrap_or(false),
                favorite: known.map(|(c, _, _)| c.favorite).unwrap_or(false),
                claimed: known.map(|(c, _, _)| c.claimed).unwrap_or(false),
                pubkey_short: SharedString::from(bytes_to_hex_upper(&e.pubkey_prefix[..4]).as_str()),
            }
        })
        .collect();

    // Favorites first, then strongest RSSI, then most recently seen.
    rows.sort_by(|a, b| {
        b.favorite
            .cmp(&a.favorite)
            .then_with(|| b.rssi_dbm.cmp(&a.rssi_dbm))
            .then_with(|| a.seen_secs.cmp(&b.seen_secs))
    });
    rows.truncate(24);

    ui.set_discovered_nodes(ModelRc::new(VecModel::from(rows)));
    ui.set_discover_scanning(scanning);
    ui.set_discover_refresh_secs(countdown);
}

/// Parses a 64-hex-character Ed25519 public key, or derives a deterministic 32-byte key from
/// `raw_key` + `raw_name` if the user entered a short label/prefix.
fn format_bytes_label(bytes: u64) -> alloc::string::String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    if bytes >= GB {
        let tenths = (bytes * 10) / GB;
        format!("{}.{} GB", tenths / 10, tenths % 10)
    } else if bytes >= MB {
        let tenths = (bytes * 10) / MB;
        format!("{}.{} MB", tenths / 10, tenths % 10)
    } else if bytes >= KB {
        let tenths = (bytes * 10) / KB;
        format!("{}.{} KB", tenths / 10, tenths % 10)
    } else {
        format!("{bytes} B")
    }
}

/// Shows the internal storage tile. It reports the browsable LittleFS volume, which is where
/// the Files app, battery history, and backups live.
fn publish_flash_usage(ui: &MetisMeshWindow, flash: &mut flash_fs::FlashFs) {
    match files::flash_usage(flash) {
        Some((used, free, total)) => {
            let pct = ((used * 100) / total.max(1)).min(100) as i32;
            ui.set_flash_used_pct(pct);
            ui.set_flash_used_label(SharedString::from(format_bytes_label(used).as_str()));
            ui.set_flash_free_label(SharedString::from(format_bytes_label(free).as_str()));
            ui.set_flash_total_label(SharedString::from(
                format!("Internal storage {}", format_bytes_label(total)).as_str(),
            ));
        }
        None => {
            ui.set_flash_used_pct(0);
            ui.set_flash_used_label(SharedString::from("0 B"));
            ui.set_flash_free_label(SharedString::from("Unavailable"));
            ui.set_flash_total_label(SharedString::from("Internal storage unavailable"));
        }
    }
}

fn publish_sd_usage(ui: &MetisMeshWindow, service: Option<&mut sd::SdService<'_, '_>>) {
    match service {
        Some(sd) => {
            let cap = sd.capacity_bytes();
            let used = sd.used_bytes_shallow().min(cap);
            let free = cap.saturating_sub(used);
            let pct = if cap > 0 {
                ((used * 100) / cap).min(100) as i32
            } else {
                0
            };
            ui.set_sd_used_pct(pct);
            ui.set_sd_used_label(SharedString::from(format_bytes_label(used).as_str()));
            ui.set_sd_free_label(SharedString::from(format_bytes_label(free).as_str()));
            ui.set_sd_total_label(SharedString::from(
                format!("{} microSD", format_bytes_label(cap)).as_str(),
            ));
        }
        None => {
            ui.set_sd_used_pct(0);
            ui.set_sd_used_label(SharedString::from("0 B"));
            ui.set_sd_free_label(SharedString::from("Not inserted"));
            ui.set_sd_total_label(SharedString::from("No microSD card"));
        }
    }
}

fn parse_or_derive_pubkey(raw_key: &str, raw_name: &str) -> [u8; 32] {
    let hex_chars: alloc::vec::Vec<u8> = raw_key
        .bytes()
        .filter(|b| b.is_ascii_hexdigit())
        .collect();
    if hex_chars.len() == 64 {
        let mut out = [0u8; 32];
        let hex_val = |b: u8| -> u8 {
            match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => 0,
            }
        };
        for i in 0..32 {
            out[i] = (hex_val(hex_chars[2 * i]) << 4) | hex_val(hex_chars[2 * i + 1]);
        }
        return out;
    }
    let mut out = [0u8; 32];
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in raw_key.bytes().chain(core::iter::once(0xFF)).chain(raw_name.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    for chunk in out.chunks_mut(8) {
        chunk.copy_from_slice(&h.to_le_bytes());
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    }
    out
}

fn show_toast(ui: &MetisMeshWindow, kind: &str, title: &str, message: &str) {
    ui.set_toast_kind(SharedString::from(kind));
    ui.set_toast_title(SharedString::from(title));
    ui.set_toast_message(SharedString::from(message));
    ui.set_toast_visible(true);
}
