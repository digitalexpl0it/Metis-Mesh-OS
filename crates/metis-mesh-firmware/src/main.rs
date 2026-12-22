//! Metis Mesh OS — Bare-Metal ESP32-S3 (LILYGO T-Deck Plus) Firmware Entry Point.

#![no_std]
#![no_main]

extern crate alloc;

mod admin;
mod admin_ui;
mod apps;
mod audio;
mod backup;
mod board;
mod boot;
mod chat_ui;
mod clock;
mod companion_bridge;
mod companion_link;
mod contacts;
mod crash;
mod discover;
mod display;
mod files;
mod flash_fs;
mod gps;
mod history;
mod host_telemetry;
mod hw_rng;
mod installer;
mod keyboard;
mod loop_chat_tx;
mod loop_mesh_rx;
mod loop_power;
mod loop_storage_hotplug;
mod loop_time_gps;
mod maps;
mod net_market;
mod ota_session;
mod packs;
mod theme_ui;
mod wallpapers;
mod pending;
mod power;
mod radio;
mod rf_diag;
mod sd;
mod storage;
mod terminal;
mod touch;
mod fxfer;
mod pkt_log;
mod trackball;
mod transfer;
mod ui_wiring;
mod wireless;
mod wireless_events;

// Standard 256-byte ESP-IDF App Descriptor placed in `.flash.appdesc` (at 0x3c000020),
// required by esp-hal 1.x's `linkall.x` and the ESP-IDF 2nd-stage bootloader.
esp_bootloader_esp_idf::esp_app_desc!();

use alloc::{format, rc::Rc, vec::Vec};
use boot::{format_bytes_label, publish_flash_usage, publish_sd_usage};
use contacts::{
    add_manual_contact, archive_contact_if_enabled, delete_contact, evict_stalest_disposable,
    parse_or_derive_pubkey, pubkey_is_full,
    stored_contact_to_item, sync_contacts_to_ui,
};
use board::{enable_peripheral_power, Aw9364Backlight, BatteryMonitor};
use loop_power::{publish_resting_mv, read_battery_adc_mv};
use loop_time_gps::apply_clock_to_ui;
use core::cell::{Cell, RefCell};
use discover::DiscoverState;
use display::{DisplayFrameBuffer, EmojiRegistry, EspSlintPlatform, LCD_HEIGHT, LCD_WIDTH};
use transfer::{TransferEvents, TransferState};
use embassy_executor::Spawner;
use embassy_time::{Duration, Instant, Timer};
use embedded_graphics_core::{
    draw_target::DrawTarget,
    pixelcolor::Rgb565,
    prelude::RgbColor,
};
use esp_hal::{
    analog::adc::{Adc, AdcCalCurve, AdcConfig, Attenuation},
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
    focus::FocusController, screen_timeout::ScreenTimeout, unlock::UnlockController, MetisMeshWindow,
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
    ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, SharedString, VecModel,
};
use keyboard::{backlight_mode, cycle_backlight_mode, set_backlight_mode, KEY_EVENTS};
use installer::{BootAction, Install, InstallFailure, Step};
use metis_mesh_core::audio::{AudioPrefs, Cue, SAMPLE_RATE_HZ};
use metis_mesh_core::gps::{format_time_hm, parse_tz_offset_secs, GpsFix};
use flash_fs::InitOutcome;
use metis_mesh_core::identity::NodeIdentity;
use metis_mesh_core::meshcore::{
    preset_for_location, region_label_from_preset, ChannelSecret, DedupCache, NodeAdvert, NodeRole,
    Packet, PayloadType, RadioConfig, RouteType, MAX_PACKET_LEN,
};
use metis_mesh_core::ota::Notice;
use metis_mesh_core::records::{StoredChannel, StoredContact};
use metis_mesh_core::settings::{advert_interval_secs, Settings, SettingsDebouncer};
use metis_mesh_ui::pack_bridge::apply_lang_pack;
use metis_mesh_ui::passphrase::{self as passphrase_ui, EntrySlot, Purpose, QueueSlot};
use metis_mesh_ui::settings_bridge::{apply_settings, read_settings};
use metis_mesh_ui::{ContactItem, MessageItem, SdEntry};
use crate::chat_ui::{
    contact_role_to_node_role, node_role_to_u8, stored_message_to_item,
};
use crate::clock::{apply_pkt_graph_to_ui, rtc_load_wall_clock, rtc_save_wall_clock, WallClock};
use radio::Sx1262Radio;
use storage::{
    load_channels, load_emoji_pack_flash, load_identity, load_settings, load_wall_clock_unix,
    save_channels, save_identity, save_settings, save_wall_clock_unix, ContactStore, InternalFlash,
    MessageStore, SettingsLoad,
};
use touch::{
    prepare_i2c_pins, set_screen_asleep as set_touch_screen_asleep, touch_task, TouchEvent,
    INPUT_BRINGUP_DONE, TOUCH_EVENTS,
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

/// A user-joined chat channel (beyond #Public) with its in-RAM message window.
pub(crate) struct ExtraChannel {
    pub(crate) id: i32,
    pub(crate) name: alloc::string::String,
    pub(crate) secret: ChannelSecret,
    pub(crate) is_private: bool,
    pub(crate) region: alloc::string::String,
    pub(crate) messages: alloc::vec::Vec<MessageItem>,
    pub(crate) unread: i32,
}

/// Number of chat bubbles shown before "load older" pagination kicks in.
const DEFAULT_VISIBLE_MESSAGES: usize = 24;

#[esp_rtos::main]
async fn main(spawner: Spawner) {
    // Printed before any HAL init so we know the image is running and can see the
    // hardware reset reason immediately.
    println!(
        "Metis Mesh OS: boot start (last reset reason: {:?})",
        esp_hal::system::reset_reason()
    );
    // Sticky Saver preference (80 or 240 MHz). Live toggles soft-reboot; cold boot
    // does not do a second post-lock-screen reboot (that flashed and cleared badges/clock).
    let cpu_clock = power::boot_cpu_clock();
    power::note_actual_boot_mhz(cpu_clock);
    let config = esp_hal::Config::default().with_cpu_clock(cpu_clock);
    // PSRAM is brought up explicitly by `esp_alloc::psram_allocator!` below (esp-hal 1.x
    // skips the bootloader's top scratch MMU entry natively, and linkall.x maps .text after
    // .rodata in EXTMEM, so we must NOT invalidate MMU entries above `_rodata_end`).
    let peripherals = esp_hal::init(config);
    let rtc = esp_hal::rtc_cntl::Rtc::new(peripherals.RTC_TIMER);
    power::hold_awake_until_ready();
    println!("Metis Mesh OS: esp_hal init OK (CPU {cpu_clock:?})");
    let skip_boot_ui = power::take_skip_boot_ui();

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
    // Shown once after the lock screen appears. Needs the heap, and must run before the
    // render loop writes new breadcrumbs.
    let mut crash_notice = crash::take_boot_report();

    let mut delay = Delay::new();

    // 2. Drive GPIO10 (BOARD_POWERON) HIGH + 100 ms stabilization delay before
    //    touching SPI, I2C, LCD, touch, keyboard, SD, or LoRa.
    let mut board_power = Output::new(peripherals.GPIO10, Level::Low, esp_hal::gpio::OutputConfig::default());
    enable_peripheral_power(&mut board_power, &delay);
    println!("Metis Mesh OS: BOARD_POWERON enabled (100 ms settled)");

    // 3. Initialize Embassy time driver (TIMG0) + optional auto light-sleep idle hook.
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    // esp-rtos owns the Embassy time driver, the scheduler, and the radio's RTOS hooks.
    // Light sleep stays gated by WakeLock until Battery Saver + screen-asleep + Wi-Fi/BT off.
    let sleep = esp_rtos::sleep::configure(peripherals.LPWR);
    esp_rtos::start_with_idle_hook(
        timg0.timer0,
        peripherals.FROM_CPU_INTR0,
        sleep.light_sleep_hook,
    );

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
    // ESP32-S3 RNG mixes the SAR ADC while ADC1 is enabled — mark before any keygen.
    hw_rng::mark_adc_ready();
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
    const FIRMWARE_VERSION: &str = env!("CARGO_PKG_VERSION");
    ui.set_firmware_version(SharedString::from(FIRMWARE_VERSION));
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
    let first_boot = matches!(load, SettingsLoad::FirstBoot(_));
    let rewrite_defaults = matches!(load, SettingsLoad::Recovered(_));
    match &load {
        SettingsLoad::Loaded(_) => println!("Metis Mesh OS: settings restored from flash"),
        SettingsLoad::FirstBoot(_) => {
            println!("Metis Mesh OS: no saved settings, assigning first-boot node name")
        }
        SettingsLoad::Recovered(_) => println!("Metis Mesh OS: settings recovered to defaults"),
        SettingsLoad::NewerImage { version, .. } => println!(
            "Metis Mesh OS: settings are from image v{version}, using defaults (not overwritten)"
        ),
    }
    let mut loaded = load.into_settings();
    // True first settings boot (empty/missing `kv`): pick a unique Metis-XXXXXXXX
    // name from 32 bits of HW RNG and persist immediately. Firmware-only upgrades
    // keep SettingsLoad::Loaded.
    if first_boot {
        let mut raw = [0u8; 4];
        hw_rng::fill_bytes(&mut raw);
        loaded.node_name = format!(
            "Metis-{:02X}{:02X}{:02X}{:02X}",
            raw[0], raw[1], raw[2], raw[3]
        );
        println!(
            "Metis Mesh OS: first-boot node name set to {}",
            loaded.node_name.as_str()
        );
    }
    apply_settings(&ui, &loaded);
    ui.set_region_label(SharedString::from(region_label_from_preset(
        loaded.lora_preset.as_str(),
    )));
    gps::GPS_POWER_CMD.signal(loaded.gps_power_mode);
    // Sync RAM Saver flag + sticky MHz. If flash settings disagree with the CPU we
    // actually booted (e.g. first enable after upgrade), reboot *now* before the
    // curtain — never after the lock screen (that flashed and cleared badges/clock).
    if power::apply_from_settings(loaded.battery_saver) {
        let _ = save_settings(&mut kv, &loaded);
        power::reboot_for_cpu_change(false);
    }
    if skip_boot_ui {
        // Live Saver toggle reboot — skip curtain; lock/shell already familiar.
        ui.set_booting(false);
        println!("Metis Mesh OS: power: skipped boot curtain (Saver toggle reboot)");
    }
    // Themes: catalog + resolved palette are applied before the first frame.
    let mut theme_ui = theme_ui::ThemeUi::new(&ui);
    {
        let lang_model: alloc::vec::Vec<SharedString> = packs::list_lang_packs(&mut flash_fs)
            .iter()
            .map(|n| SharedString::from(n.as_str()))
            .collect();
        ui.set_installed_lang_packs(ModelRc::new(VecModel::from(lang_model)));
        let active_lang = packs::load_lang_pack(&mut flash_fs, &loaded.language);
        apply_lang_pack(&ui, active_lang.as_ref());
        theme_ui.poll(&ui, &mut flash_fs, None);
    }
    let mut last_language = loaded.language.clone();
    let launcher_apps = apps::populate_app_shortcuts(&ui, &loaded.pinned_apps);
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
    if first_boot || rewrite_defaults {
        match save_settings(&mut kv, &loaded) {
            Ok(()) => {
                settings_debouncer.on_saved();
                if first_boot {
                    show_toast(
                        &ui,
                        "info",
                        "Device Name",
                        &format!(
                            "Name set to {} — change in Settings → Profile.",
                            loaded.node_name.as_str()
                        ),
                    );
                }
            }
            Err(_) => println!(
                "Metis Mesh OS: could not persist {} settings; will retry",
                if first_boot { "first-boot" } else { "recovered" }
            ),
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
    let booted_slot = storage::booted_ota_slot();
    println!(
        "Metis Mesh OS: OTA selected slot {} seq {} ({:?}); MMU booted slot {:?}",
        boot_state.choice.slot,
        boot_state.choice.seq,
        boot_state.choice.state,
        booted_slot
    );
    if let (Some(booted), selected) = (booted_slot, boot_state.choice.slot) {
        if booted != selected {
            println!(
                "Metis Mesh OS: OTA MISMATCH — otadata wants slot {selected} but MMU is on slot {booted}"
            );
            ui.set_firmware_status(SharedString::from(alloc::format!(
                "OTA mismatch: otadata slot {selected}, running slot {booted}. Use USB Update."
            )));
            show_toast(
                &ui,
                "warn",
                "Firmware slot",
                "Update did not switch slots — flash over USB, then retry Wi-Fi OTA.",
            );
        }
    }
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
    // Surface which slot is running next to the version string (helps diagnose Wi-Fi OTA).
    {
        let slot = booted_slot.unwrap_or(boot_state.choice.slot);
        ui.set_firmware_version(SharedString::from(alloc::format!(
            "{FIRMWARE_VERSION} (ota_{slot})"
        )));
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

    // Encrypted backups: callbacks collect keys, the KDF runs in the render loop.
    let passphrase: Rc<EntrySlot> = Rc::new(RefCell::new(None));
    let pending_backup: Rc<QueueSlot> = Rc::new(RefCell::new(None));
    // Peer being claimed while the ClaimAdmin passphrase overlay is open.
    let claim_target: Rc<Cell<Option<[u8; 32]>>> = Rc::new(Cell::new(None));
    ui_wiring::wire_passphrase(&ui, &passphrase, &pending_backup, &claim_target);
    {
        let ui_weak = ui.as_weak();
        let saved_brightness = saved_brightness.clone();
        let backlight = backlight.clone();
        ui.on_factory_reset_requested(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut defaults = Settings::default();
            // Never leave the well-known BT PIN live after reset — same path as
            // first boot. Unlock PIN stays cleared (defaults).
            randomize_bt_pin_settings(&mut defaults);
            apply_settings(&ui, &defaults);
            ui.set_bt_pin(SharedString::from(defaults.bt_pin.as_str()));
            ui.set_region_label(SharedString::from(region_label_from_preset(
                defaults.lora_preset.as_str(),
            )));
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

    // Light-sleep wake: DIO1 (radio listen) + trackball click. Do **not** claim
    // GPIO16 (GT911 INT strap/IRQ) or GPIO46 (KEY_INT) as permanent Inputs — that
    // broke touch bring-up on hardware.
    power::set_light_sleep_ready(true);
    println!("Metis Mesh OS: light-sleep wake armed (DIO1 + trackball click + timers)");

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

    let pending = pending::Pending::new();
    let pending_file_action = pending.files.clone();
    let pending_market_action = pending.market.clone();
    let pending_discover_scan = pending.discover_scan.clone();
    let pending_discover_add = pending.discover_add.clone();
    let pending_discover_fav = pending.discover_fav.clone();
    let pending_discover_filter = pending.discover_filter.clone();
    let pending_delete_contact = pending.delete_contact.clone();
    let pending_add_contact = pending.add_contact.clone();
    let pending_block_contact = pending.block_contact.clone();
    let mut current_files_path = alloc::string::String::from("/flash");
    let mut current_listing: alloc::vec::Vec<files::Listed> = alloc::vec::Vec::new();
    let mut format_card_next = false;
    let mut format_flash_next = false;
    let mut market_rt = apps::MarketRuntime::new(&mut flash_fs, &mut kv, sd.as_mut());
    market_rt.sync_models(&ui, sd.as_ref().is_some_and(|s| s.is_mounted()));
    apps::sync_drawer_apps(&ui, &launcher_apps, &market_rt.installed);
    ui_wiring::wire_common(&ui, &pending);
    // Salt and nonce source for backups (ADC already enabled — see hw_rng).
    let mut rng = Rng::new();

    // Spawn the 2.4 GHz radio tasks. Both are lazy: no radio is brought up until Wi-Fi or
    // Bluetooth is enabled, so the idle power draw and heap use stay at zero.
    spawn_logged(&spawner, wireless::wifi_task(peripherals.WIFI), "Wi-Fi");
    spawn_logged(&spawner, wireless::ble_task(peripherals.BT), "BLE");

    ui_wiring::wire_wireless(&ui, &pending.wifi_pass);

    // Honor persisted Wi-Fi / BLE settings on boot (both default false, so nothing powers up
    // unless the user explicitly left them enabled).
    let mut last_wifi_on = loaded.wifi_on;
    let mut last_bt_on = loaded.bt_on;
    let mut last_bt_companion = loaded.bt_companion_ble;
    let mut last_bt_name = loaded.node_name.clone();
    let mut last_region_preset = loaded.lora_preset.clone();
    if last_wifi_on {
        wireless::send_cmd(wireless::WirelessCmd::SetWifiEnabled {
            enabled: true,
            saved_ssid: loaded.wifi_ssid.clone(),
            saved_passphrase: loaded.wifi_passphrase.clone(),
        });
    }

    // Discard one ADC sample so the SAR has mixed into the RNG pool before keygen.
    let _ = read_battery_adc_mv(&mut adc1, &mut bat_pin);

    // Persistent Ed25519 node identity in internal flash (`kv` partition, no SD needed).
    // Drawn only after ADC enable + discard sample (Wi-Fi/BT may still be off).
    let identity = match load_identity(&mut kv) {
        Some(id) => {
            println!("Metis Mesh OS: node identity loaded ({})", id.public_key_short_hex());
            id
        }
        None => {
            let mut seed = [0u8; 32];
            hw_rng::fill_bytes(&mut seed);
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
    // Full 64-hex key kept for the official MeshCore share URI / QR (UI marquee stays short).
    let identity_pubkey_hex = identity.public_key_hex();
    {
        let (img, uri) = metis_mesh_ui::qr_img::render_contact_qr(
            ui.get_node_name().as_str(),
            &identity_pubkey_hex,
            104,
        );
        ui.set_contact_qr_image(img);
        ui.set_contact_share_uri(SharedString::from(uri.as_str()));
    }
    let mut last_contact_share_name = alloc::string::String::from(ui.get_node_name().as_str());
    let mut admin = admin::AdminState::load(&mut kv, &identity);

    // Bluetooth bring-up order matters: PIN and saved bonds are queued before the BLE session
    // starts, so the first session already has the right passkey and bond table.
    // Replace the factory default `123456` with a random 6-digit PIN on first boot.
    let mut loaded = loaded;
    if loaded.bt_pin.trim().is_empty() || loaded.bt_pin.trim() == "123456" {
        randomize_bt_pin_settings(&mut loaded);
        ui.set_bt_pin(SharedString::from(loaded.bt_pin.as_str()));
        println!("Metis Mesh OS: randomized BT PIN (was default 123456)");
    }
    let mut last_bt_pin = wireless::parse_bt_pin(&loaded.bt_pin).unwrap_or(100_000);
    wireless::send_cmd(wireless::WirelessCmd::SetBtPin { pin: last_bt_pin });
    let saved_bonds = storage::load_ble_bonds(&mut kv);
    ui.set_bt_bond_count(wireless_events::bond_count(&saved_bonds));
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
    wireless::send_companion_snapshot(
        ui.get_node_name().as_str(),
        &identity,
        &active_radio_cfg,
        0,
        wireless::companion_channels(&ChannelSecret::public(), &[]),
        Vec::new(),
        0,
        ui.get_path_hash_bytes().clamp(1, 3) as u8,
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
            let mode = power::desired_listen_mode();
            match r.apply_listen_mode(mode) {
                Ok(()) => println!(
                    "Metis Mesh OS: SX1262 ready @ {} Hz (SF{}, BW {} Hz, {} dBm) -> {:?}",
                    r.config().freq_hz,
                    r.config().sf,
                    r.config().bw_hz,
                    r.config().tx_dbm,
                    mode
                ),
                Err(e) => println!("Metis Mesh OS: SX1262 listen arm failed ({e:?})"),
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
    // One-shot Flood after radio ready when Settings → Advert On Boot is enabled.
    let mut boot_advert_pending = loaded.advert_on_boot;
    let mut last_flood_advert = Instant::now();
    let mut last_zero_hop_advert = Instant::now();

    // Live #Public + user-joined channels state & callbacks.
    let public_secret = ChannelSecret::public();
    let chat = ui_wiring::ChatCells::new();
    {
        let restored = load_channels(&mut kv);
        if !restored.is_empty() {
            let mut chs = chat.extra_channels.borrow_mut();
            let mut id = 1i32;
            for sc in restored {
                chs.push(ExtraChannel {
                    id,
                    name: sc.name,
                    secret: ChannelSecret(sc.secret),
                    is_private: sc.is_private,
                    region: sc.region,
                    messages: alloc::vec::Vec::new(),
                    unread: 0,
                });
                id += 1;
            }
            chat.next_channel_id.set(id);
            println!("Metis Mesh OS: restored {} saved channel(s) from flash", chs.len());
        }
    }
    ui.set_unread_channels(0);
    ui.set_unread_dms(0);
    ui.set_unread_mentions(0);
    ui.set_packets_heard(0);
    ui.set_latest_rx_source(SharedString::new());
    ui.set_latest_rx_sender(SharedString::new());
    ui.set_latest_rx_body(SharedString::new());
    ui.set_latest_rx_count(0);
    ui.set_latest_rx_is_dm(false);

    // Seed #Public conversation so it is immediately ready to open and chat in.
    let refresh_public_conv = {
        let extra_channels = chat.extra_channels.clone();
        move |ui: &MetisMeshWindow, preview: &str, time: &str, unread: i32| {
            ui_wiring::refresh_conversations(ui, &extra_channels, preview, time, unread)
        }
    };
    refresh_public_conv(&ui, "MeshCore #Public channel — tap to chat", "now", 0);
    ui_wiring::wire_unlock_pin(&ui);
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
    ui_wiring::wire_chat(&ui, &chat, public_secret, &emoji_registry);
    let ui_wiring::ChatCells {
        public_messages,
        extra_channels,
        next_channel_id,
        channels_dirty,
        public_visible_limit,
        public_unread,
        mention_unread,
        next_msg_id,
        pending_chat_tx,
        heard_logs,
        open_heard_msg_id,
        blocked_senders,
        pending_clear_history,
        pending_save_shared,
    } = chat;
    // Hydrate the in-RAM blocklist from persisted Settings CSV (apply_settings already ran).
    {
        let list = metis_mesh_core::settings::blocked_senders_from_csv(
            ui.get_blocked_senders_csv().as_str(),
        );
        *blocked_senders.borrow_mut() = list.clone();
        ui_wiring::sync_blocked_users_ui(&ui, &list);
    }
    // Maps app intent flags (handlers live in `pump_map` in the main loop).
    let pending_map_download: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let pending_map_refresh: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let pending_map_filter: Rc<RefCell<alloc::string::String>> =
        Rc::new(RefCell::new(alloc::string::String::new()));
    let pending_map_focus: Rc<RefCell<Option<(f64, f64)>>> = Rc::new(RefCell::new(None));
    let pending_map_pan: Rc<RefCell<(f32, f32)>> = Rc::new(RefCell::new((0.0, 0.0)));
    let pending_map_recenter: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    maps::wire_map_callbacks(
        &ui,
        &pending_map_download,
        &pending_map_refresh,
        &pending_map_filter,
        &pending_map_pan,
        &pending_map_recenter,
    );
    ui_wiring::wire_gps_pin(&ui, &pending_map_focus);

    let mut rx_buf = alloc::vec![0u8; MAX_PACKET_LEN].into_boxed_slice();
    let mut dedup: DedupCache<64> = DedupCache::new();
    // Maps outgoing channel packet dedup_hash -> (MessageItem.id, conv_id) so repeated copies increment heard_count.
    let mut recent_tx_hashes: alloc::vec::Vec<([u8; 8], i32, i32)> = alloc::vec::Vec::new();
    // Wall clock with WADAMESH-style source hierarchy:
    //   0 = Floor (last time saved to flash, cold-boot restored message) / single unconfirmed peer
    //   1 = PeerConsensus (2+ distinct peers agreeing within +/-5 min) / Wi-Fi (HTTPS Date)
    //   2 = GpsUtc (authoritative GNSS time — always wins)
    let mut wall_clock = WallClock::default();
    let mut peer_clock_votes: alloc::vec::Vec<([u8; 32], u32, Instant)> = alloc::vec::Vec::new();
    let boot_tz_str = ui.get_timezone();
    println!(
        "Metis Mesh OS: clock tz='{}' (offset={}s)",
        boot_tz_str.as_str(),
        parse_tz_offset_secs(boot_tz_str.as_str())
    );
    // RTC fast RAM survives soft reboot only. Hard power-off wipes it — fall back to
    // the last GPS/mesh-synced Unix time stored in the kv DualSlot.
    if let Some(rtc_unix) = rtc_load_wall_clock(&rtc) {
        wall_clock.set(rtc_unix, 1);
        apply_clock_to_ui(&ui, rtc_unix);
        println!("Metis Mesh OS: clock preloaded from ESP32-S3 RTC ({})", rtc_unix);
    } else if let Some(flash_unix) = load_wall_clock_unix(&mut kv) {
        // Rank 0: this is stale by however long the device was off, so the first mesh
        // peer, Wi-Fi time or GPS fix may replace it.
        wall_clock.set(flash_unix, 0);
        rtc_save_wall_clock(&rtc, flash_unix);
        apply_clock_to_ui(&ui, flash_unix);
        println!(
            "Metis Mesh OS: clock preloaded from flash ({flash_unix}) — may lag by power-off duration"
        );
    } else {
        ui.set_time_str(SharedString::from("--:--"));
        ui.set_ampm_str(SharedString::new());
    }
    let mut last_clock_ui_update = Instant::now();
    let mut last_wall_clock_flash = Instant::now();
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
                    if metis_mesh_core::settings::is_blocked_sender(
                        &blocked_senders.borrow(),
                        &m.sender_name,
                    ) {
                        continue;
                    }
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
        // Do not seed wall_clock from stored #Public history — forged GrpTxt
        // timestamps could set a false clock. RTC / GNSS / verified advert votes only.
        let _ = max_ts;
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
    let mut discover = DiscoverState::default();
    let mut discover_was_open: bool = false;
    let mut discover_reprobed: bool = false;
    let mut last_discover_tick = Instant::now();
    let mut last_discover_probe: Option<Instant> = None;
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
                    c.claimed && metis_mesh_core::contact_keys::keys_match_secure(&c.public_key, &e.pubkey).is_some()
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
                !c.deleted && metis_mesh_core::contact_keys::keys_match_secure(&c.public_key, &e.pubkey).is_some()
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
    let pending_info_open: Rc<RefCell<Option<alloc::string::String>>> = Rc::new(RefCell::new(None));
    let pending_info_action: Rc<Cell<Option<admin_ui::InfoAction>>> = Rc::new(Cell::new(None));
    let mut device_info_node: Option<alloc::string::String> = None;
    let mut claims_dirty = false;
    let mut admin_was_open = false;
    // Claim tapped before the node's advert (full key) was heard; the advert
    // handler opens the password prompt as soon as the full key arrives.
    let mut pending_claim_prefix: Option<[u8; 8]> = None;
    let admin_events: Rc<admin::AdminEvents> = Rc::new(admin::AdminEvents::default());
    admin_ui::wire_info_admin_callbacks(&ui, &pending_info_open, &pending_info_action, &admin_events);

    // Terminal: callbacks only raise intent flags; `handle_terminal` (inside
    // the admin pump) runs local commands or logs in to a claimed repeater
    // with the saved admin password and runs the raw CLI there.
    let terminal_events: Rc<terminal::TerminalEvents> = Rc::new(terminal::TerminalEvents::default());
    let mut terminal_state = terminal::TerminalState::default();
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
    terminal::term_push(&mut terminal_state, &ui, "Metis Mesh OS Terminal");
    terminal::term_push(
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
    let fxfer_events: Rc<fxfer::FxferEvents> = Rc::new(fxfer::FxferEvents::default());
    let mut fxfer_state = fxfer::FxferState::default();

    let mut packets_heard_total: i32 = 0;
    // 48 half-hour buckets for today's packets-heard lock-screen graph.
    let mut pkt_slots: [u32; 48] = [0; 48];
    let mut pkt_day_num: Option<i64> = None;
    let mut pkt_graph_dirty = false;
    let mut pkt_log = pkt_log::PktLogRing::default();
    let mut contacts_dirty = false;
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
    // Region not chosen yet and GPS can still pick it: the Home tile says so, and automatic
    // adverts wait (bounded) so a fresh install doesn't announce itself on the wrong frequency.
    let mut region_pending_prev = false;
    let mut latest_skyplot: Option<metis_mesh_core::gps::GpsSkyplot> = None;
    // Swept-spectrum engine (Spectrum `.mapp`): while that app is open and
    // scanning, the loop borrows the SX1262 from the mesh, sweeps 96 bins a
    // few at a time, and restores the mesh config when the scan stops.
    let mut spectrum = radio::SpectrumEngine::new(active_radio_cfg.freq_hz);
    // RF Doctor (`RF.MAP`): idle-floor sampling + self-noise / reach / fixes while open.
    let mut rf_diag = rf_diag::RfDiagEngine::new(active_radio_cfg);
    let mut last_mapp_tick = Instant::now();
    let mut market_was_open = false;
    let mut market_banner_until: Option<Instant> = None;
    let mut wifi_connected_toast_sent = false;

    // Firmware install: Settings buttons raise flags; jobs run in the main loop (SD / flash).
    let install_requested = Rc::new(Cell::new(false));
    let check_ota_requested = Rc::new(Cell::new(false));
    let install_wifi_requested = Rc::new(Cell::new(false));
    {
        let install_requested = install_requested.clone();
        ui.on_install_firmware(move || install_requested.set(true));
    }
    {
        let check_ota_requested = check_ota_requested.clone();
        ui.on_check_firmware_update(move || check_ota_requested.set(true));
    }
    {
        let install_wifi_requested = install_wifi_requested.clone();
        ui.on_install_firmware_wifi(move || install_wifi_requested.set(true));
    }
    let cancel_install_requested = Rc::new(Cell::new(false));
    {
        let cancel_install_requested = cancel_install_requested.clone();
        ui.on_cancel_firmware_install(move || cancel_install_requested.set(true));
    }
    let mut installer_job: Option<Install> = None;
    let mut ota_session = ota_session::OtaSession::default();
    let mut confirm_retry_at_ms: u64 = 0;
    // Tracks `save_to_sd` so turning it on live catches the SD archives up.
    // Seeded from settings before the early boot SD poll (which may archive).
    let mut sd_archive_enabled = ui.get_save_to_sd();
    let mut last_history_write = Instant::now();

    let mut last_bat_poll = Instant::now();
    let mut charge_anchor: Option<(u8, Instant)> = None;
    let mut discharge_ratchet = metis_mesh_core::battery::DischargeRatchet::new();
    // When the charging state last changed (used for USB unplug snap timing).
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
        let (bat_mv, pct) = battery.update(adc_mv, 0);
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
        publish_resting_mv(&ui, bat_mv);
        battery_samples.push(metis_mesh_core::battery::BatterySample {
            pct: ui.get_battery_pct().clamp(0, 100) as u8,
            charging,
            awake: !ui.get_screen_asleep() || !power::battery_saver_on(),
            screen_on: !ui.get_screen_asleep(),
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
            "Metis Mesh OS: battery initial = {}.{:02} V ({}% shown, chg={}, adc={} mV)",
            bat_mv / 1000,
            (bat_mv % 1000) / 10,
            pct,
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
    // Must run the full mount path (Market/drawer rescan): MarketRuntime was
    // created before the card was mounted, and later heartbeats only see NoChange.
    ui.set_boot_status(SharedString::from("Checking microSD..."));
    if let Some(service) = sd.as_mut() {
        match service.poll() {
            sd::SdEvent::Mounted => {
                loop_storage_hotplug::on_sd_mounted(
                    &ui,
                    service,
                    &mut kv,
                    &mut flash_fs,
                    &emoji_registry,
                    &mut market_rt,
                    &launcher_apps,
                    &mut battery_samples,
                    last_language.as_str(),
                    &mut sd_msg_archive,
                    &mut sd_contact_archive,
                    sd_archive_enabled,
                );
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
    let mut panel_asleep = false;
    let mut last_battery_saver = loaded.battery_saver;
    let mut last_gps_power_mode = loaded.gps_power_mode;
    let mut last_force_continuous = false;

    crash::start_watchdog(TimerGroup::new(peripherals.TIMG1).wdt);

    loop {
        crash::feed_watchdog();
        crash::set_stage("main loop");
        let now_ms = Instant::now().as_millis();
        let screen_asleep = ui.get_screen_asleep();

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
                if panel_asleep {
                    let _ = frame_buffer.display.wake(&mut delay);
                    panel_asleep = false;
                }
                set_touch_screen_asleep(false);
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
                if panel_asleep {
                    let _ = frame_buffer.display.wake(&mut delay);
                    panel_asleep = false;
                }
                set_touch_screen_asleep(false);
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
                if panel_asleep {
                    let _ = frame_buffer.display.wake(&mut delay);
                    panel_asleep = false;
                }
                set_touch_screen_asleep(false);
                backlight
                    .borrow_mut()
                    .set_level(saved_brightness.get().max(1), &delay);
                ui.set_screen_asleep(false);
                println!("Metis Mesh OS: wake from screen timeout (trackball)");
                // Swallow click-only wakes so a press does not also activate a control;
                // Steps still dispatch so the first roll after sleep scrolls/navigates.
                if matches!(
                    event,
                    TrackballEvent::ClickDown | TrackballEvent::ClickUp
                ) {
                    continue;
                }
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

        // Screen idle timeout -> blackout backlight, sleep peripherals, auto-lock if enabled.
        if screen_timeout.tick(now_ms, ui.get_screen_timeout_idx(), ui.get_booting()) {
            backlight.borrow_mut().set_level(0, &delay);
            set_touch_screen_asleep(true);
            if !panel_asleep {
                let _ = frame_buffer.display.sleep(&mut delay);
                panel_asleep = true;
            }
            ui.set_screen_asleep(true);
            let auto_lock = ui.get_lock_when_screen_off();
            if auto_lock {
                ui.set_locked(true);
                // Drop any private-channel hex parked in Slint while locked.
                ui.set_open_conversation_secret(SharedString::new());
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
        loop_power::poll_battery(
            &ui,
            tx_settled,
            &mut adc1,
            &mut bat_pin,
            &mut battery,
            &mut charge_detector,
            &mut discharge_ratchet,
            &mut last_bat_poll,
            &mut charge_anchor,
            &mut last_charge_edge,
            &extra_channels.borrow(),
            &public_secret,
            &identity,
            &active_radio_cfg,
        );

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
        crash::set_stage("microSD poll");
        loop_storage_hotplug::poll_sd(
            &ui,
            &mut sd,
            &mut kv,
            &mut flash_fs,
            &emoji_registry,
            &mut market_rt,
            &launcher_apps,
            &mut battery_samples,
            &last_language,
            &mut sd_msg_archive,
            &mut sd_contact_archive,
            &mut sd_archive_enabled,
            &mut last_sd_poll,
        );

        // Persist user-joined channels to internal flash (`kv` partition) on add/remove.
        if channels_dirty.replace(false) {
            let snapshot: alloc::vec::Vec<StoredChannel> = extra_channels
                .borrow()
                .iter()
                .map(|c| StoredChannel {
                    name: c.name.clone(),
                    secret: c.secret.0,
                    is_private: c.is_private,
                    region: c.region.clone(),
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
                pending::FileAction::OpenPath(path) => {
                    if files::split(&path).is_some() {
                        current_files_path = path;
                        needs_refresh = true;
                    }
                }
                pending::FileAction::NavigateUp => {
                    current_files_path = files::parent(&current_files_path);
                    needs_refresh = true;
                }
                pending::FileAction::OpenDir(id) => {
                    if let Some(entry) = current_listing.get(id as usize) {
                        if entry.is_dir {
                            current_files_path = files::join(&current_files_path, &entry.name);
                            needs_refresh = true;
                        }
                    }
                }
                pending::FileAction::DeleteEntry(id) => {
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
                pending::FileAction::RenameEntry(id, new_name) => {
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
                pending::FileAction::FormatCard => {
                    if sd.is_some() {
                        ui.set_sd_formatting(true);
                        format_card_next = true;
                    } else {
                        show_toast(&ui, "error", "Format Failed", "No microSD card inserted.");
                    }
                }
                pending::FileAction::FormatFlash => {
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

        // Drain GNSS before Market HostTelemetry so GPS.MAP Launch / 1 Hz ticks see the
        // latest fix (polling after market left the app stuck on "Searching...").
        if let Some(fix) = gps::GPS_FIX.try_take() {
            if ui.get_gps_on() {
                latest_gps_fix = Some(fix);
                if let Some(unix) = fix.utc_unix_secs {
                    wall_clock.set(unix, 2);
                    rtc_save_wall_clock(&rtc, unix);
                    let _ = save_wall_clock_unix(&mut kv, unix);
                    last_wall_clock_flash = Instant::now();
                    apply_clock_to_ui(&ui, unix);
                }
            } else {
                latest_gps_fix = None;
                latest_skyplot = None;
            }
        }
        if ui.get_gps_on() {
            if let Some(sky) = gps::GPS_SKYPLOT.try_take() {
                latest_skyplot = Some(sky);
            }
        } else {
            let _ = gps::GPS_SKYPLOT.try_take();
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
                    ui.set_region_label(SharedString::from(region_label_from_preset(preset.name)));
                    last_region_preset = alloc::string::String::from(preset.name);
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

        let region_pending = !ui.get_lora_preset_locked() && ui.get_gps_on();
        if region_pending != region_pending_prev {
            region_pending_prev = region_pending;
            let preset = ui.get_lora_preset();
            ui.set_region_label(SharedString::from(if region_pending {
                "Detecting…"
            } else {
                region_label_from_preset(preset.as_str())
            }));
        }
        // Without a fix (indoors) adverts go out after 10 minutes anyway.
        let region_hold = region_pending && Instant::now().as_secs() < 600;

        // Metis Market & .mapp runtime host actions (out-of-line in `apps::handle_action`).
        // Opening Market rescans local storage only when it changed outside the Market
        // (`apps::request_market_rescan`); installs and SD hot-plug already rescan. The
        // network is only used when the user taps Sync, and
        // updates only install from the Updates button: background installs write flash
        // on this loop and made the whole device crawl.
        let market_open_now = ui.get_active_app().as_str() == "market";
        let opened_market = market_open_now && !market_was_open;
        if opened_market
            && apps::market_rescan_requested()
            && market_rt.running.is_none()
            && pending_market_action.borrow().is_none()
            && !ui.get_market_syncing()
        {
            *pending_market_action.borrow_mut() = Some(apps::MarketAction::RescanLocal);
        }
        market_was_open = market_open_now;

        // Swept spectrum: owns the radio while the Spectrum app is open and
        // scanning (mesh RX/TX below is gated on `spec_owns_radio`). Opening
        // the app auto-starts a scan; closing it or pressing Stop restores
        // the mesh configuration and continuous RX.
        let spectrum_running =
            market_open_now && ui.get_market_active_app_id().as_str() == "spectrum";
        let spec_owns_radio =
            spectrum.step(spectrum_running, active_radio_cfg, &mut radio);
        {
            let rfd_running = market_open_now
                && !spec_owns_radio
                && ui.get_market_active_app_id().as_str() == rf_diag::APP_ID;
            let mut set_backlight = |level: u8| backlight.borrow_mut().set_level(level, &delay);
            let mut env = rf_diag::RfdEnv {
                ui: &ui,
                cfg: active_radio_cfg,
                airtime: &airtime,
                discover_scanning: discover.scanning,
                discover_results: &discover.results,
                gps_fix: latest_gps_fix,
                gps_power_mode: last_gps_power_mode,
                brightness: saved_brightness.get(),
                screen_asleep,
                set_backlight: &mut set_backlight,
            };
            rf_diag.step(rfd_running, &mut env, &mut radio);
        }

        // 1 Hz live auto-refresh while a `.mapp` app is open (live GPS skyplot/coords, RF spectrum, etc.).
        if market_rt.running.is_some()
            && market_open_now
            && last_mapp_tick.elapsed() >= Duration::from_secs(1)
        {
            last_mapp_tick = Instant::now();
            if spectrum.scanning {
                spectrum.state.push_waterfall_row();
            }
            if pending_market_action.borrow().is_none() {
                *pending_market_action.borrow_mut() = Some(apps::MarketAction::AppEvent(0));
            }
        }

        if let Some(action) = pending_market_action.borrow_mut().take() {
            crash::set_stage("Market action");
            host_telemetry::run_market_action(
                action,
                &ui,
                &mut market_rt,
                &mut flash_fs,
                &mut kv,
                &emoji_registry,
                &mut sd,
                latest_gps_fix,
                &latest_skyplot,
                smoothed_rssi_dbm,
                smoothed_snr_x10,
                &public_messages,
                &extra_channels,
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
                &mut spectrum,
                active_radio_cfg,
                &mut radio,
                &airtime,
                &heard_contacts,
                &pkt_log,
                &fxfer_state,
                &fxfer_events,
                &mut rf_diag,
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
        // Theme picker: lazy thumbnails, save requests, live palette apply.
        crash::set_stage("Display & Theme");
        theme_ui.poll(&ui, &mut flash_fs, sd.as_mut());
        crash::set_stage("main loop");
        // Invalid / empty PIN strings keep the last good value — never silently
        // re-apply the factory `123456` fallback.
        if let Some(cur_bt_pin) = wireless::parse_bt_pin(ui.get_bt_pin().as_str()) {
            if cur_bt_pin != last_bt_pin {
                last_bt_pin = cur_bt_pin;
                wireless::send_cmd(wireless::WirelessCmd::SetBtPin { pin: cur_bt_pin });
            }
        }
        let cur_bt_on = ui.get_bt_on();
        let cur_bt_companion = ui.get_bt_companion_ble();
        let cur_bt_name = alloc::string::String::from(ui.get_node_name().as_str());
        let bt_was_on = last_bt_on;
        let bt_name_changed = cur_bt_on && cur_bt_name != last_bt_name;
        if cur_bt_on != last_bt_on
            || (cur_bt_on && cur_bt_companion != last_bt_companion)
            || bt_name_changed
        {
            last_bt_on = cur_bt_on;
            last_bt_companion = cur_bt_companion;
            last_bt_name = cur_bt_name.clone();
            if cur_bt_on {
                if !(bt_name_changed && bt_was_on) {
                    ui.set_bt_status(SharedString::from("Starting BLE…"));
                }
            } else {
                ui.set_bt_scanning(false);
                ui.set_bt_status(SharedString::from(""));
            }
            wireless::send_cmd(wireless::WirelessCmd::SetBtEnabled {
                enabled: cur_bt_on,
                companion_ble: cur_bt_companion,
                device_name: cur_bt_name,
            });
        }
        {
            crash::set_stage("Wi-Fi/BT events");
            let mut companion_intents = Vec::new();
            wireless_events::drain_wireless_events(
                &ui,
                &identity,
                &mut kv,
                &emoji_registry,
                &pending.wifi_pass,
                &mut wifi_connected_toast_sent,
                &mut market_rt,
                &mut market_banner_until,
                &launcher_apps,
                &mut flash_fs,
                &mut sd,
                &mut transfer_state,
                &mut fxfer_state,
                &mut map_state,
                &mut contact_store,
                &mut sd_contact_archive,
                &mut heard_contacts,
                contacts_filter,
                contacts_sort,
                &contacts_search,
                &mut contacts_page,
                &mut companion_intents,
                &mut ota_session,
                FIRMWARE_VERSION,
            );
            if !companion_intents.is_empty() {
                let mut companion_ctx = companion_bridge::CompanionBridgeCtx {
                    ui: &ui,
                    identity: &identity,
                    rtc: &rtc,
                    wall_clock: &mut wall_clock,
                    kv: &mut kv,
                    heard_contacts: &mut heard_contacts,
                    heard_nodes: &mut heard_nodes,
                    contact_store: &mut contact_store,
                    extra_channels: &extra_channels,
                    public_messages: &public_messages,
                    public_unread: &public_unread,
                    next_channel_id: &next_channel_id,
                    channels_dirty: &channels_dirty,
                    public_secret: &public_secret,
                    pending_advert: &pending_advert,
                    pending_chat_tx: &pending_chat_tx,
                    active_radio_cfg: &mut active_radio_cfg,
                    admin: &mut admin,
                    rng: &mut rng,
                    contacts_dirty: &mut contacts_dirty,
                    contacts_filter,
                    contacts_sort,
                    contacts_search: &contacts_search,
                    contacts_page: &mut contacts_page,
                };
                companion_bridge::apply_intents(
                    &mut companion_ctx,
                    companion_intents,
                    &mut sd,
                    &mut sd_contact_archive,
                );
            }
        }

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
                // "Awake" means the UI loop is in the fast path (not Saver screen-asleep).
                // Light sleep may still park the CPU between ticks when permitted.
                awake: !ui.get_screen_asleep() || !power::battery_saver_on(),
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

        // Persist settings changes (debounced, see SettingsDebouncer above).
        if last_settings_check.elapsed() >= Duration::from_millis(250) {
            last_settings_check = Instant::now();
            let snapshot = read_settings(&ui, backlight_mode().into());
            audio::set_prefs(AudioPrefs::from_settings(&snapshot));
            focus.set_scroll_speed(snapshot.trackball_scroll_speed);

            if snapshot.node_name != last_contact_share_name {
                last_contact_share_name = snapshot.node_name.clone();
                let (img, uri) = metis_mesh_ui::qr_img::render_contact_qr(
                    &snapshot.node_name,
                    &identity_pubkey_hex,
                    104,
                );
                ui.set_contact_qr_image(img);
                ui.set_contact_share_uri(SharedString::from(uri.as_str()));
            }

            if snapshot.lora_preset != last_region_preset {
                last_region_preset = snapshot.lora_preset.clone();
                ui.set_region_label(SharedString::from(region_label_from_preset(
                    snapshot.lora_preset.as_str(),
                )));
            }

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
                    match r
                        .apply_config(desired_cfg)
                        .and_then(|()| r.apply_listen_mode(power::desired_listen_mode()))
                    {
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

            if snapshot.gps_power_mode != last_gps_power_mode {
                last_gps_power_mode = snapshot.gps_power_mode;
                gps::GPS_POWER_CMD.signal(snapshot.gps_power_mode);
                println!(
                    "Metis Mesh OS: GNSS power mode -> {}",
                    metis_mesh_core::settings::gps_power_mode_label(snapshot.gps_power_mode)
                );
            }

            // Battery Saver: listen mode applies live; CPU MHz needs a soft reboot.
            if snapshot.battery_saver != last_battery_saver {
                last_battery_saver = snapshot.battery_saver;
                let need_reboot = power::apply_from_settings(snapshot.battery_saver);
                // Don't poke SX1262 mid duty-cycle sleep if we're about to reboot anyway
                // (BUSY stays high in the sleep window → BusyTimeout).
                if !need_reboot {
                    if let Some(r) = radio.as_mut().filter(|_| !spec_owns_radio) {
                        let mode = power::desired_listen_mode();
                        match r.apply_listen_mode(mode) {
                            Ok(()) => println!("Metis Mesh OS: power: listen mode -> {mode:?}"),
                            Err(e) => println!("Metis Mesh OS: power: listen mode failed ({e:?})"),
                        }
                    }
                }
                if need_reboot {
                    if save_settings(&mut kv, &snapshot).is_ok() {
                        settings_debouncer.on_saved();
                    }
                    let u = wall_clock.now_unix();
                    if u >= crate::clock::MIN_VALID_UNIX {
                        rtc_save_wall_clock(&rtc, u);
                        let _ = save_wall_clock_unix(&mut kv, u);
                    }
                    show_toast(
                        &ui,
                        "info",
                        "Battery Saver",
                        "Rebooting to apply CPU clock…",
                    );
                    power::reboot_for_cpu_change(true);
                }
            }

            let now = Instant::now().as_millis();
            if let Some(to_save) = settings_debouncer.observe(now, &snapshot) {
                let _busy = power::BusyGuard::acquire();
                if save_settings(&mut kv, &to_save).is_ok() {
                    settings_debouncer.on_saved();
                }
            }
        }

        // Refresh top-bar & lock-screen clock every 5 seconds once synced from GPS or mesh.
        if last_clock_ui_update.elapsed() >= Duration::from_secs(5) {
            last_clock_ui_update = Instant::now();
            // Wi-Fi time (HTTPS `Date:` header) ranks with mesh consensus; GPS still wins.
            if let Some(unix) = crate::net_market::take_net_time() {
                if unix >= crate::clock::MIN_VALID_UNIX && wall_clock.source() != Some(2) {
                    wall_clock.set(unix, 1);
                    rtc_save_wall_clock(&rtc, unix);
                    let _ = save_wall_clock_unix(&mut kv, unix);
                    last_wall_clock_flash = Instant::now();
                }
            }
            if let Some((base_unix, synced_at, _)) = *wall_clock {
                let now_unix = base_unix.saturating_add(synced_at.elapsed().as_secs() as u32);
                apply_clock_to_ui(&ui, now_unix);
                // Throttle flash wear: refresh the power-cut-safe stamp every ~5 minutes.
                if now_unix >= crate::clock::MIN_VALID_UNIX
                    && last_wall_clock_flash.elapsed() >= Duration::from_secs(300)
                {
                    rtc_save_wall_clock(&rtc, now_unix);
                    let _ = save_wall_clock_unix(&mut kv, now_unix);
                    last_wall_clock_flash = Instant::now();
                }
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
                    pkt_graph_dirty = false;
                } else if pkt_graph_dirty {
                    pkt_graph_dirty = false;
                    apply_pkt_graph_to_ui(&ui, &pkt_slots);
                }
            }
        }

        // Outgoing channel message TX (#Public or any user-joined channel).
        // Deferred (not dropped) while the spectrum sweep owns the radio.
        loop_chat_tx::pump_outgoing(
            &ui,
            &pending_chat_tx,
            spec_owns_radio,
            &mut || {
                slint::platform::update_timers_and_animations();
                window.draw_if_needed(|renderer| {
                    frame_buffer.render_and_flush(renderer);
                });
            },
            &mut radio,
            &mut airtime,
            &mut dedup,
            &mut tx_flood_total,
            &mut recent_tx_hashes,
            &mut msg_store,
            &mut kv,
            &mut sd,
            &mut sd_msg_archive,
            &public_messages,
            &public_visible_limit,
            &public_unread,
            &extra_channels,
            &public_secret,
            &emoji_registry,
            &next_msg_id,
            wall_clock,
            &refresh_public_conv,
        );

        // Companion MeshCore app: DMs, repeater requests, ACKs and PATH returns (one per loop).
        companion_link::pump(
            &mut companion_link::LinkTx {
                ui: &ui,
                identity: &identity,
                radio: &mut radio,
                airtime: &mut airtime,
                dedup: &mut dedup,
                tx_flood_total: &mut tx_flood_total,
                wall_clock,
            },
            spec_owns_radio,
        );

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
                archive_contact_if_enabled(&ui, &mut sd, &mut sd_contact_archive, &stored);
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
        if let Some(del_prefix) = pending_delete_contact.borrow_mut().take() {
            claims_dirty |= delete_contact(
                &ui, &del_prefix, &mut heard_contacts, &mut heard_nodes, &mut contact_store,
                &mut kv, &mut sd, &mut sd_contact_archive, &mut admin, &identity, &mut rng,
                contacts_filter, contacts_sort, &contacts_search, &mut contacts_page,
            );
        }

        // Contacts "Block" — resolve display name by pubkey prefix and add to the GrpTxt blocklist.
        if let Some(block_prefix) = pending_block_contact.borrow_mut().take() {
            if let Some(prefix) =
                metis_mesh_core::contact_keys::parse_pubkey_prefix_hex(&block_prefix)
            {
                let matches: alloc::vec::Vec<usize> = heard_contacts
                    .iter()
                    .enumerate()
                    .filter(|(_, (c, _, _))| !c.deleted && c.public_key[..8] == prefix)
                    .map(|(i, _)| i)
                    .collect();
                let ambiguous = if matches.len() > 1 {
                    let full = matches
                        .iter()
                        .filter(|&&i| pubkey_is_full(&heard_contacts[i].0.public_key))
                        .count();
                    full > 1 || (full == 0 && matches.len() > 1)
                } else {
                    false
                };
                if ambiguous {
                    show_toast(&ui, "warn", "Block", "Ambiguous contact — open Device Info");
                } else if let Some(&pos) = matches.first() {
                    let name = heard_contacts[pos].0.name.clone();
                    let added = ui_wiring::block_sender_name(&ui, &blocked_senders, &name);
                    ui_wiring::purge_blocked_messages(
                        &public_messages,
                        &extra_channels,
                        &blocked_senders.borrow(),
                    );
                    if ui.get_open_conversation_id() == 0 {
                        crate::chat_ui::sync_public_messages_to_ui(
                            &ui,
                            &public_messages.borrow(),
                            public_visible_limit.get(),
                        );
                    } else if let Some(ch) = extra_channels
                        .borrow()
                        .iter()
                        .find(|c| c.id == ui.get_open_conversation_id())
                    {
                        crate::chat_ui::sync_public_messages_to_ui(
                            &ui,
                            &ch.messages,
                            DEFAULT_VISIBLE_MESSAGES,
                        );
                    }
                    if added
                        || metis_mesh_core::settings::is_blocked_sender(
                            &blocked_senders.borrow(),
                            &name,
                        )
                    {
                        show_toast(&ui, "warn", "Sender Blocked", &name);
                    }
                } else {
                    show_toast(&ui, "warn", "Block", "Contact not found");
                }
            } else {
                show_toast(&ui, "warn", "Block", "Invalid contact key");
            }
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
            discover.repeaters_only = ro;
            discover::sync_discover_to_ui(
                &ui,
                &discover.results,
                &heard_contacts,
                discover.repeaters_only,
                discover.scanning,
                discover.countdown,
            );
        }
        if let Some(prefix) = pending_discover_add.borrow_mut().take() {
            discover::handle_discover_add_or_fav(
                &ui,
                &prefix,
                false,
                &discover.results,
                &mut heard_contacts,
                &mut contact_store,
                &mut kv,
                &mut sd,
                &mut sd_contact_archive,
                contacts_filter,
                contacts_sort,
                &contacts_search,
                &mut contacts_page,
                discover.repeaters_only,
                discover.scanning,
                discover.countdown,
            );
        }
        if let Some(prefix) = pending_discover_fav.borrow_mut().take() {
            discover::handle_discover_add_or_fav(
                &ui,
                &prefix,
                true,
                &discover.results,
                &mut heard_contacts,
                &mut contact_store,
                &mut kv,
                &mut sd,
                &mut sd_contact_archive,
                contacts_filter,
                contacts_sort,
                &contacts_search,
                &mut contacts_page,
                discover.repeaters_only,
                discover.scanning,
                discover.countdown,
            );
        }
        if !spec_owns_radio && pending_discover_scan.take() {
            let can_probe = last_discover_probe
                .map(|t| t.elapsed() >= Duration::from_secs(3))
                .unwrap_or(true);
            if can_probe {
                last_discover_probe = Some(Instant::now());
                discover.results.clear();
                discover.scanning = true;
                discover_reprobed = false;
                discover.countdown = 15;
                last_discover_tick = Instant::now();
                discover::send_discover_req(
                    &ui,
                    &mut radio,
                    &mut dedup,
                    &mut tx_direct_total,
                    &mut airtime,
                    &mut discover.scan_tag,
                    &discover.results,
                    &heard_contacts,
                    discover.repeaters_only,
                    discover.countdown,
                    false,
                );
            }
        }
        if discover_open_now && !discover_was_open {
            discover::sync_discover_to_ui(
                &ui,
                &discover.results,
                &heard_contacts,
                discover.repeaters_only,
                discover.scanning,
                discover.countdown,
            );
        } else if discover.scanning && last_discover_tick.elapsed() >= Duration::from_secs(1) {
            last_discover_tick = Instant::now();
            if discover.countdown <= 1 {
                discover.countdown = 0;
                discover.scanning = false;
            } else {
                discover.countdown -= 1;
            }
            // One mid-scan re-probe (same tag) when the first probe heard nothing —
            // a single collided Direct request must not waste the whole 15 s scan.
            if discover.scanning
                && !discover_reprobed
                && discover.countdown <= 10
                && discover.results.is_empty()
            {
                discover_reprobed = true;
                last_discover_probe = Some(Instant::now());
                println!("Metis Mesh OS: Discover re-probe (no results yet, same tag)");
                discover::send_discover_req(
                    &ui,
                    &mut radio,
                    &mut dedup,
                    &mut tx_direct_total,
                    &mut airtime,
                    &mut discover.scan_tag,
                    &discover.results,
                    &heard_contacts,
                    discover.repeaters_only,
                    discover.countdown,
                    true,
                );
            }
            if discover_open_now {
                discover::sync_discover_to_ui(
                    &ui,
                    &discover.results,
                    &heard_contacts,
                    discover.repeaters_only,
                    discover.scanning,
                    discover.countdown,
                );
            }
        }
        discover_was_open = discover_open_now;

        // Device Info / Claim / Admin — kept out of the async main body for Xtensa L32R range.
        claims_dirty |= admin_ui::pump_device_info_and_admin(
            &ui,
            &identity,
            &mut kv,
            &mut rng,
            &mut radio,
            &mut dedup,
            &mut tx_flood_total,
            &mut airtime,
            *wall_clock,
            latest_gps_fix.and_then(|f| f.location_e6()),
            &mut admin,
            &admin_events,
            &pending_info_open,
            &pending_info_action,
            &claim_target,
            &passphrase,
            &mut device_info_node,
            &mut heard_contacts,
            &discover.results,
            &mut contact_store,
            &mut sd,
            &mut sd_contact_archive,
            contacts_filter,
            contacts_sort,
            &contacts_search,
            &mut contacts_page,
            discover.repeaters_only,
            discover.scanning,
            discover.countdown,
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
        maps::pump_map(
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
            &pending_map_recenter,
        );

        // Transfer (BLE contact exchange) lifecycle: start/stop advertising
        // with the screen, 60 s screen timeout, confirm-before-save decisions.
        transfer::pump_transfer(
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

        // Framework file-xfer (`perm::BLE_XFER`): intents + 30 s consent timeout.
        {
            let app_id = market_rt
                .running
                .as_ref()
                .map(|(b, _, _)| b.manifest.id.as_str())
                .unwrap_or("");
            let want = market_rt
                .running
                .as_ref()
                .is_some_and(|(b, _, _)| b.manifest.permissions & metis_mesh_core::mapp::perm::BLE_XFER != 0);
            if want || fxfer_state.consent_pending || fxfer_state.state != 0 {
                fxfer::pump(
                    &mut fxfer_state,
                    &fxfer_events,
                    &ui,
                    &mut sd,
                    app_id,
                    ui.get_bt_on(),
                );
            }
        }

        // SX1262 LoRa TX (queued Advertise) + non-blocking RX poll (single GPIO read when idle).
        // The advert stays queued while the spectrum sweep owns the radio.
        // Auto schedule / on-boot Flood share the same queue (one advert per loop).
        if !spec_owns_radio && radio.is_some() && pending_advert.borrow().is_none() && !region_hold {
            if boot_advert_pending {
                boot_advert_pending = false;
                *pending_advert.borrow_mut() =
                    Some(alloc::string::String::from("flood"));
                println!("Metis Mesh OS: advert on boot queued (Flood)");
            } else if !discover.scanning {
                if let Some(secs) =
                    advert_interval_secs(ui.get_advert_flood_interval().as_str())
                {
                    if last_flood_advert.elapsed() >= Duration::from_secs(secs) {
                        last_flood_advert = Instant::now();
                        *pending_advert.borrow_mut() =
                            Some(alloc::string::String::from("flood"));
                    }
                }
                if pending_advert.borrow().is_none() {
                    if let Some(secs) =
                        advert_interval_secs(ui.get_advert_zero_hop_interval().as_str())
                    {
                        if last_zero_hop_advert.elapsed() >= Duration::from_secs(secs) {
                            last_zero_hop_advert = Instant::now();
                            *pending_advert.borrow_mut() =
                                Some(alloc::string::String::from("zero_hop"));
                        }
                    }
                }
            }
        }

        if let Some(mode) = if spec_owns_radio {
            None
        } else {
            pending_advert.borrow_mut().take()
        } {
            let is_flood = mode == "flood";
            let route = if is_flood { RouteType::Flood } else { RouteType::Direct };
            let name = ui.get_node_name();
            let ts = {
                let u = wall_clock.now_unix();
                if u >= 1_700_000_000 {
                    u
                } else {
                    (Instant::now().as_secs() & 0xFFFF_FFFF) as u32
                }
            };
            let payload = NodeAdvert::build_signed(
                &identity,
                ts,
                NodeRole::Chat,
                name.as_str(),
                latest_gps_fix.and_then(|f| f.location_e6()),
            );
            let pkt = Packet::new(route, PayloadType::Advert, payload);
            let tx_route = if is_flood {
                radio::TxRoute::Flood
            } else {
                radio::TxRoute::Direct
            };
            match radio::tx_packet(
                &mut radio,
                &mut dedup,
                &mut airtime,
                &mut tx_flood_total,
                Some(&mut tx_direct_total),
                tx_route,
                &pkt,
            ) {
                Ok(wire_len) => {
                    if is_flood {
                        last_flood_advert = Instant::now();
                    } else {
                        last_zero_hop_advert = Instant::now();
                    }
                    let freq_mhz = radio
                        .as_ref()
                        .map(|r| r.config().freq_hz / 1_000_000)
                        .unwrap_or(0);
                    println!(
                        "Metis Mesh OS: LoRa TX {} advert ({} B)",
                        mode, wire_len
                    );
                    show_toast(
                        &ui,
                        "success",
                        if is_flood { "Flood Advert Sent" } else { "Zero-Hop Advert Sent" },
                        &format!("{} B on {} MHz", wire_len, freq_mhz),
                    );
                }
                Err("Radio offline") => {
                    show_toast(&ui, "warn", "Radio Offline", "SX1262 did not initialize at boot.");
                }
                Err(_) => {
                    show_toast(&ui, "error", "Radio TX Failed", "Transmit failed");
                }
            }
        }

        if let Some(r) = radio.as_mut().filter(|_| !spec_owns_radio) {
            crash::set_stage("LoRa receive");
            let mut rx = loop_mesh_rx::MeshRx {
                ui: &ui,
                identity: &identity,
                rtc: &rtc,
                public_secret: &public_secret,
                rx_buf: &mut rx_buf[..],
                airtime: &mut airtime,
                dedup: &mut dedup,
                smoothed_rssi_dbm: &mut smoothed_rssi_dbm,
                smoothed_snr_x10: &mut smoothed_snr_x10,
                rx_flood_total: &mut rx_flood_total,
                rx_direct_total: &mut rx_direct_total,
                wall_clock: &mut wall_clock,
                peer_clock_votes: &mut peer_clock_votes,
                heard_nodes: &mut heard_nodes,
                heard_contacts: &mut heard_contacts,
                contact_store: &mut contact_store,
                msg_store: &mut msg_store,
                kv: &mut kv,
                rng: &mut rng,
                sd: &mut sd,
                sd_contact_archive: &mut sd_contact_archive,
                sd_msg_archive: &mut sd_msg_archive,
                contacts_filter,
                contacts_sort,
                contacts_search: &contacts_search,
                contacts_page: &mut contacts_page,
                discover_results: &mut discover.results,
                discover_scanning: discover.scanning,
                discover_repeaters_only: discover.repeaters_only,
                discover_countdown: discover.countdown,
                discover_scan_tag: discover.scan_tag,
                pkt_graph_dirty: &mut pkt_graph_dirty,
                contacts_dirty: &mut contacts_dirty,
                admin: &mut admin,
                claims_dirty: &mut claims_dirty,
                pending_claim_prefix: &mut pending_claim_prefix,
                claim_target: &claim_target,
                passphrase: &passphrase,
                recent_tx_hashes: &recent_tx_hashes,
                heard_logs: &heard_logs,
                open_heard_msg_id: &open_heard_msg_id,
                public_messages: &public_messages,
                public_visible_limit: &public_visible_limit,
                public_unread: &public_unread,
                mention_unread: &mention_unread,
                extra_channels: &extra_channels,
                blocked_senders: &blocked_senders,
                next_msg_id: &next_msg_id,
                emoji_registry: &emoji_registry,
                refresh_public_conv: &refresh_public_conv,
                packets_heard_total: &mut packets_heard_total,
                pkt_day_num: &mut pkt_day_num,
                pkt_slots: &mut pkt_slots,
                pkt_log: &mut pkt_log,
            };
            if loop_mesh_rx::pump_rx(r, &mut rx) == loop_mesh_rx::RxFlow::SkipIteration {
                continue;
            }
            if contacts_dirty {
                contacts_dirty = false;
                sync_contacts_to_ui(
                    &ui,
                    &heard_contacts,
                    contacts_filter,
                    contacts_sort,
                    &contacts_search,
                    &mut contacts_page,
                );
                let mv = u32::try_from(ui.get_battery_resting_mv().max(0)).unwrap_or(0);
                let companion_ctx = companion_bridge::CompanionBridgeCtx {
                    ui: &ui,
                    identity: &identity,
                    rtc: &rtc,
                    wall_clock: &mut wall_clock,
                    kv: &mut kv,
                    heard_contacts: &mut heard_contacts,
                    heard_nodes: &mut heard_nodes,
                    contact_store: &mut contact_store,
                    extra_channels: &extra_channels,
                    public_messages: &public_messages,
                    public_unread: &public_unread,
                    next_channel_id: &next_channel_id,
                    channels_dirty: &channels_dirty,
                    public_secret: &public_secret,
                    pending_advert: &pending_advert,
                    pending_chat_tx: &pending_chat_tx,
                    active_radio_cfg: &mut active_radio_cfg,
                    admin: &mut admin,
                    rng: &mut rng,
                    contacts_dirty: &mut contacts_dirty,
                    contacts_filter,
                    contacts_sort,
                    contacts_search: &contacts_search,
                    contacts_page: &mut contacts_page,
                };
                companion_bridge::refresh_companion_snapshot(&companion_ctx, mv);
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
            if discover.scanning {
                show_toast(&ui, "info", "Signal Probe", "Discover scan already running");
            } else {
                discover::send_discover_req(
                    &ui,
                    &mut radio,
                    &mut dedup,
                    &mut tx_direct_total,
                    &mut airtime,
                    &mut discover.scan_tag,
                    &discover.results,
                    &heard_contacts,
                    true,
                    discover.countdown,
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
            if !discover.scanning
                && !spec_owns_radio
                && radio.is_some()
                && last_signal_probe.elapsed() >= Duration::from_secs(interval_secs)
            {
                last_signal_probe = Instant::now();
                // Reuse the live tag once one exists so background probes stay
                // toast-quiet (send_discover_req only announces fresh scans).
                let reuse = discover.scan_tag != 0;
                discover::send_discover_req(
                    &ui,
                    &mut radio,
                    &mut dedup,
                    &mut tx_direct_total,
                    &mut airtime,
                    &mut discover.scan_tag,
                    &discover.results,
                    &heard_contacts,
                    true,
                    discover.countdown,
                    reuse,
                );
                println!("Metis Mesh OS: signal auto-probe sent (every {interval_secs}s)");
            }
        } else {
            // Disabled: keep the timer reset so enabling starts a fresh interval.
            last_signal_probe = Instant::now();
        }

        // Claim verify replies arrive in the LoRa RX path above; finish before the next draw.
        claims_dirty |= admin_ui::complete_claim_verify(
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
        let now_unix = wall_clock.now_unix();
        unlock.set_pin_lock(
            &ui,
            ui.get_pin_lock_enabled(),
            ui.get_unlock_pin_hash().as_str(),
            ui.get_unlock_pin_len().max(0) as usize,
            ui.get_unlock_pin_salt().as_str(),
            ui.get_unlock_pin_fails().max(0) as u32,
            ui.get_unlock_pin_lockout_until().max(0) as u32,
            now_unix,
        );
        unlock.tick(&ui, now_ms);
        let (fails, lockout_until) = unlock.pin_security_snapshot(now_unix);
        if i32::from(fails) != ui.get_unlock_pin_fails()
            || lockout_until as i32 != ui.get_unlock_pin_lockout_until()
        {
            ui.set_unlock_pin_fails(i32::from(fails));
            ui.set_unlock_pin_lockout_until(lockout_until as i32);
        }
        focus.tick(&ui, now_ms);

        crash::set_stage("screen redraw");
        slint::platform::update_timers_and_animations();
        // Skip LCD flush while the panel is in SLPIN under Battery Saver (dirty draws resume on wake).
        if !(screen_asleep && power::battery_saver_on() && panel_asleep) {
            power::with_boost(|| {
                window.draw_if_needed(|renderer| {
                    frame_buffer.render_and_flush(renderer);
                });
            });
        }

        // Passphrase-protected backup work. It starts one frame after the "Working" state
        // was queued, so the user sees it before the device blocks for the KDF.
        if let Some(op) = passphrase_ui::take_ready(&pending_backup) {
            let _boost = power::BusyGuard::acquire();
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
                        let wall_unix = {
                            let u = wall_clock.now_unix();
                            if u >= crate::clock::MIN_VALID_UNIX {
                                Some(u)
                            } else {
                                None
                            }
                        };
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
                            ui.set_region_label(SharedString::from(region_label_from_preset(
                                restored.lora_preset.as_str(),
                            )));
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
            admin_ui::refresh_claim_views(
                &ui,
                &heard_contacts,
                &discover.results,
                &admin.claims,
                device_info_node.as_deref(),
                discover.repeaters_only,
                discover.scanning,
                discover.countdown,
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

        // Wi-Fi OTA: Check for update / Install over Wi-Fi.
        // Require a real DHCP IPv4 — "Connected: … (DHCP…)" / "(no IP)" still start
        // with "Connected" but DNS will fail until an address is assigned.
        let wifi_status = ui.get_wifi_status();
        let wifi_up = wifi_has_ipv4(wifi_status.as_str());
        ui.set_ota_wifi_ready(wifi_up && installer::FIRMWARE_PUBLIC_KEY.is_some());
        if check_ota_requested.replace(false) {
            if !wifi_up {
                let msg = if wifi_status.as_str().contains("(no IP)")
                    || wifi_status.as_str().contains("(DHCP")
                {
                    "Wi-Fi has no IP yet — wait for DHCP, or reconnect."
                } else {
                    "Connect Wi-Fi to check for updates."
                };
                ui.set_firmware_status(SharedString::from(msg));
                show_toast(&ui, "warn", "Firmware update", msg);
            } else if installer::FIRMWARE_PUBLIC_KEY.is_none() {
                ui.set_firmware_status(SharedString::from(
                    InstallFailure::NoPublicKey.message(),
                ));
            } else {
                ui.set_firmware_status(SharedString::from("Checking for updates…"));
                wireless::send_cmd(wireless::WirelessCmd::OtaCheck);
            }
        }
        crash::set_stage("firmware update");
        if install_wifi_requested.replace(false)
            && installer_job.is_none()
            && !ota_session.download_active
        {
            match ota_session.pending.clone() {
                // Refuse before downloading anything: the installer would reject the image
                // anyway, after the user waited for megabytes to arrive.
                Some(_) if boot_state.install_blocker.is_some() => {
                    let msg = boot_state
                        .install_blocker
                        .map_or("Installs are off this boot.", InstallFailure::message);
                    ui.set_firmware_status(SharedString::from(msg));
                    show_toast(&ui, "warn", "Firmware update", msg);
                }
                Some(manifest) if wifi_up => {
                    let id = wireless::begin_ota_request();
                    let queued = wireless::try_send_cmd(wireless::WirelessCmd::OtaDownload {
                        id,
                        image_url: manifest.image_url(),
                        sig_url: manifest.sig_url(),
                        expected_size: manifest.size,
                    });
                    if queued {
                        ota_session.begin_download(now_ms);
                        ui.set_ota_update_available(false);
                        ui.set_firmware_progress(0.0);
                        ui.set_firmware_cancellable(true);
                        ui.set_firmware_status(SharedString::from(
                            "Waiting for Wi-Fi, then downloading…",
                        ));
                        println!(
                            "Metis Mesh OS: Wi-Fi OTA download requested (v{}, request {id})",
                            manifest.version
                        );
                    } else {
                        wireless::cancel_ota_request();
                        let msg = "Wi-Fi is busy with other downloads. Try again in a minute.";
                        ui.set_firmware_status(SharedString::from(msg));
                        show_toast(&ui, "warn", "Firmware update", msg);
                    }
                }
                Some(_) => {
                    ui.set_firmware_status(SharedString::from("Connect Wi-Fi to install."));
                }
                None => {
                    ui.set_firmware_status(SharedString::from(
                        "Check for an update first.",
                    ));
                }
            }
        }

        // Cancel: safe at any point before commit (the running slot is never touched).
        if cancel_install_requested.replace(false)
            && (installer_job.is_some() || ota_session.download_active)
        {
            installer_job = None;
            ota_session.clear_download();
            ui.set_firmware_progress(-1.0);
            ui.set_firmware_cancellable(false);
            ui.set_ota_update_available(ota_session.pending.is_some());
            let msg = "Update cancelled. The current firmware is unchanged.";
            ui.set_firmware_status(SharedString::from(msg));
            show_toast(&ui, "info", "Firmware update", msg);
            println!("Metis Mesh OS: firmware install cancelled by user");
        }

        // A download that stops making progress fails with a reason instead of sitting at
        // the same percentage forever.
        if let Some(job) = installer_job.as_ref().filter(|j| j.needs_wifi_chunks()) {
            ota_session.note_bytes(job.wifi_bytes_received(), now_ms);
        }
        if installer_job.as_ref().map_or(true, |j| j.needs_wifi_chunks()) {
            if let Some(reason) = ota_session.stall_reason(now_ms) {
                println!("Metis Mesh OS: Wi-Fi OTA stalled ({reason})");
                installer_job = None;
                ota_session.clear_download();
                ui.set_firmware_progress(-1.0);
                ui.set_firmware_cancellable(false);
                ui.set_ota_update_available(ota_session.pending.is_some());
                ui.set_firmware_status(SharedString::from(reason));
                show_toast(&ui, "error", "Install stopped", reason);
            }
        }
        // Start Wi-Fi install once the signature handshake is ready.
        if installer_job.is_none() {
            if let Some((len, sig)) = wireless::take_ota_install_start() {
                match Install::start_wifi(&boot_state, len, &sig) {
                    Ok(job) if ota_session.download_active => {
                        installer_job = Some(job);
                        ui.set_firmware_status(SharedString::from(
                            "Downloading and writing. Keep the device powered on.",
                        ));
                        println!("Metis Mesh OS: Wi-Fi firmware install started");
                    }
                    // Signature from a request that was cancelled meanwhile.
                    Ok(_) => wireless::cancel_ota_request(),
                    Err(failure) => {
                        ota_session.clear_download();
                        ui.set_firmware_progress(-1.0);
                        ui.set_firmware_cancellable(false);
                        ui.set_ota_update_available(ota_session.pending.is_some());
                        ui.set_firmware_status(SharedString::from(failure.message()));
                        show_toast(&ui, "error", "Install stopped", failure.message());
                    }
                }
            }
        }

        // SD firmware install: start when requested (one at a time).
        if install_requested.replace(false) && installer_job.is_none() {
            match sd.as_mut() {
                Some(service) => match Install::start(service, &boot_state) {
                    Ok(job) => {
                        installer_job = Some(job);
                        ui.set_firmware_progress(0.0);
                        ui.set_firmware_cancellable(true);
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
        if ota_session.abort_install {
            installer_job = None;
            ota_session.clear_download();
            ui.set_ota_update_available(ota_session.pending.is_some());
        }
        if let Some(job) = installer_job.as_mut() {
            let step = if job.needs_wifi_chunks() {
                let mut last = Step::Working(job.percent());
                while let Ok(chunk) = wireless::OTA_CHUNKS.try_receive() {
                    match job.push_wifi_chunk(&mut kv, &chunk) {
                        Ok(s) => last = s,
                        Err(failure) => last = Step::Failed(failure),
                    }
                    if matches!(last, Step::Failed(_) | Step::Installed) {
                        break;
                    }
                    if job.needs_flash_steps() {
                        break;
                    }
                }
                // HTTPS finished: if chunks are drained but Write is incomplete, fail loudly
                // instead of sitting at ~69% until a manual reboot leaves the old slot running.
                if !matches!(last, Step::Failed(_))
                    && job.needs_wifi_chunks()
                    && wireless::OTA_CHUNKS.is_empty()
                {
                    if let Some(done) = ota_session.download_done_bytes {
                        match job.finish_wifi_stream(done) {
                            Ok(s) => last = s,
                            Err(failure) => last = Step::Failed(failure),
                        }
                    }
                }
                last
            } else if job.needs_flash_steps() {
                job.step_flash(&mut kv)
            } else {
                match sd.as_mut() {
                    Some(service) => job.step(service, &mut kv),
                    None => Step::Failed(InstallFailure::Card),
                }
            };
            match step {
                Step::Working(percent) => {
                    ui.set_firmware_progress(f32::from(percent));
                    if let Some(job) = installer_job.as_ref() {
                        if job.needs_wifi_chunks() {
                            let mb = |b: u32| f64::from(b) / (1024.0 * 1024.0);
                            let status = alloc::format!(
                                "Downloading and writing {:.1} / {:.1} MB",
                                mb(job.wifi_bytes_received()),
                                mb(job.image_len())
                            );
                            if ui.get_firmware_status().as_str() != status {
                                ui.set_firmware_status(SharedString::from(status));
                            }
                        } else if job.needs_flash_steps()
                            && !ui.get_firmware_status().starts_with("Checking")
                        {
                            ui.set_firmware_status(SharedString::from(
                                "Checking what was written. Keep the device powered on.",
                            ));
                        }
                    }
                }
                Step::Installed => {
                    ui.set_firmware_cancellable(false);
                    ota_session.pending = None;
                    ota_session.clear_download();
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
                    ota_session.clear_download();
                    ui.set_firmware_progress(-1.0);
                    ui.set_firmware_cancellable(false);
                    ui.set_ota_update_available(ota_session.pending.is_some());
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

        // Tell the user once, after the lock screen is up, that the last restart was a crash
        // or a hang (the details are also in the USB log).
        if crash_notice.is_some() && !ui.get_booting() && ui.get_locked() {
            if let Some(msg) = crash_notice.take() {
                show_toast(&ui, "warn", "Restarted", &msg);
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

        // Continuous RX overrides for Spectrum / Discover / RF Doctor (instantaneous
        // RSSI is only valid in continuous RX; post-TX is timed inside power).
        let force_rx = discover.scanning || spec_owns_radio || rf_diag.wants_continuous_rx();
        if force_rx != last_force_continuous {
            last_force_continuous = force_rx;
            power::set_force_continuous(force_rx);
        }
        // Re-arm when post-TX window ends or force-continuous edges change listen policy.
        if !spec_owns_radio {
            if let Some(r) = radio.as_mut() {
                let mode = power::desired_listen_mode();
                if r.listen_mode() != mode {
                    if let Err(e) = r.apply_listen_mode(mode) {
                        println!("Metis Mesh OS: power: listen sync failed ({e:?})");
                    } else {
                        println!("Metis Mesh OS: power: listen mode -> {mode:?}");
                    }
                }
            }
        }

        // Light sleep only when Saver + screen asleep + radios off.
        let permit_ls = power::light_sleep_permitted(
            ui.get_wifi_on(),
            ui.get_bt_on(),
            screen_asleep,
        );
        power::sync_light_sleep_gate(permit_ls);

        Timer::after(power::loop_delay(screen_asleep)).await;
    }
}

/// Restarts the device via `esp_hal::system::software_reset` (diverging `!` return).
/// Assigns a random 6-digit Bluetooth PIN (100000–999999) into Settings.
pub(crate) fn randomize_bt_pin_settings(settings: &mut Settings) {
    let mut raw = [0u8; 4];
    hw_rng::fill_bytes(&mut raw);
    let pin = 100_000 + (u32::from_le_bytes(raw) % 900_000);
    settings.bt_pin = alloc::format!("{pin:06}");
}

pub(crate) fn restart() -> ! {
    esp_hal::system::software_reset()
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

pub(crate) fn show_toast(ui: &MetisMeshWindow, kind: &str, title: &str, message: &str) {
    ui.set_toast_kind(SharedString::from(kind));
    ui.set_toast_title(SharedString::from(title));
    ui.set_toast_message(SharedString::from(message));
    ui.set_toast_visible(true);
}

/// True when Settings Wi-Fi status shows an assigned IPv4 (not DHCP-in-progress / no-IP).
fn wifi_has_ipv4(status: &str) -> bool {
    if !status.starts_with("Connected:") {
        return false;
    }
    if status.contains("(DHCP") || status.contains("(no IP)") {
        return false;
    }
    // Prefer "Connected: ssid (a.b.c.d)" — require a dotted quad in the status.
    status.split(|c: char| !c.is_ascii_digit() && c != '.')
        .any(|tok| tok.parse::<core::net::Ipv4Addr>().is_ok())
}
