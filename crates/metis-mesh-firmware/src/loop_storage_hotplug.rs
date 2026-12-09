//! microSD mount / pack-cache / market refresh helpers (carved from `async fn main`).

use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;

use embassy_time::{Duration, Instant};
use esp_println::println;
use metis_mesh_core::battery::BatterySample;
use metis_mesh_ui::pack_bridge::{apply_lang_pack, apply_theme_pack};
use metis_mesh_ui::{AppShortcut, MetisMeshWindow};
use slint::{ModelRc, SharedString, VecModel};

use crate::apps::MarketRuntime;
use crate::boot::{publish_flash_usage, publish_sd_usage};
use crate::flash_fs::FlashFs;
use crate::history::{self, SdAppendCursor};
use crate::packs;
use crate::sd::{SdEvent, SdService};
use crate::storage::{peek_emoji_pack_flash, save_emoji_pack_flash, InternalFlash};
use crate::display::EmojiRegistry;

/// Battery history samples kept in RAM (one per 10 min → 24 h).
const HISTORY_KEEP: usize = 144;

/// Post-mount work shared by the early boot SD poll and the 3 s heartbeat.
/// Must run whenever the card newly mounts: later heartbeats only see `NoChange`,
/// so skipping this at boot left `/sd/APPS/` out of the App Drawer until Market refresh.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn on_sd_mounted(
    ui: &MetisMeshWindow,
    service: &mut SdService<'_, '_>,
    kv: &mut InternalFlash,
    flash_fs: &mut FlashFs,
    emoji_registry: &RefCell<EmojiRegistry>,
    market_rt: &mut MarketRuntime,
    launcher_apps: &Rc<RefCell<Vec<AppShortcut>>>,
    battery_samples: &mut Vec<BatterySample>,
    last_language: &str,
    last_theme_pack: &str,
    sd_msg_archive: &mut SdAppendCursor,
    sd_contact_archive: &mut SdAppendCursor,
    archive_enabled: bool,
) {
    println!(
        "Metis Mesh OS: microSD mounted ({} MB)",
        service.capacity_bytes() / (1024 * 1024)
    );
    ui.set_sd_card_mounted(true);
    ui.set_sd_needs_format(false);
    publish_sd_usage(ui, Some(service));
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
                    let keep_from = samples.len().saturating_sub(HISTORY_KEEP);
                    *battery_samples = samples[keep_from..].to_vec();
                    println!(
                        "Metis Mesh OS: battery history seeded from microSD ({} samples)",
                        samples.len()
                    );
                }
            }
            Err(e) => println!("Metis Mesh OS: battery history unreadable ({:?})", e),
        }
    }
    publish_battery_history(ui, battery_samples);
    if archive_enabled {
        sync_archives(service, sd_msg_archive, sd_contact_archive);
    }
    load_emoji_pack_from_sd(ui, service, kv, flash_fs, emoji_registry);

    // Auto-cache any valid language (.lpk) and theme (.the/.theme) packs from
    // microSD (/LANG/ and /THEMES/) into internal /flash/ so they persist even
    // when the SD card is removed.
    let (lang_imp, theme_imp, _wallpaper_imp) = packs::import_from_sd(service, flash_fs);
    if lang_imp > 0 || theme_imp > 0 {
        refresh_installed_packs(ui, flash_fs, last_language, last_theme_pack);
    }
    // Always refresh discovery on SD mount so /sd/wpaper sideloads appear.
    crate::wallpapers::publish_wallpaper_models(ui, flash_fs, Some(&mut *service));
    crate::wallpapers::refresh_wallpaper_image(ui, flash_fs, Some(&mut *service));
    // Refresh Metis Market & App Drawer so SD-hosted apps, Move to SD/Flash
    // buttons, and /sd/MARKET/ sideloads appear immediately on SD mount.
    market_rt.rescan_and_sync(ui, launcher_apps, flash_fs, kv, Some(service));
}

/// microSD heartbeat (every 3 s): mounts a newly inserted card, drops a removed one, keeps
/// the SD archives in step with the live `save_to_sd` toggle, seeds battery history, caches
/// emoji / language / theme packs into internal flash, and refreshes Market + App Drawer.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn poll_sd(
    ui: &MetisMeshWindow,
    sd: &mut Option<SdService<'_, '_>>,
    kv: &mut InternalFlash,
    flash_fs: &mut FlashFs,
    emoji_registry: &RefCell<EmojiRegistry>,
    market_rt: &mut MarketRuntime,
    launcher_apps: &Rc<RefCell<Vec<AppShortcut>>>,
    battery_samples: &mut Vec<BatterySample>,
    last_language: &str,
    last_theme_pack: &str,
    sd_msg_archive: &mut SdAppendCursor,
    sd_contact_archive: &mut SdAppendCursor,
    sd_archive_enabled: &mut bool,
    last_sd_poll: &mut Instant,
) {
    if last_sd_poll.elapsed() < Duration::from_secs(3) {
        return;
    }
    if let Some(service) = sd.as_mut() {
        // Live `save_to_sd` toggle: when archiving turns on with a card already mounted,
        // catch the archives up now instead of waiting for the next mount.
        let archive_enabled = ui.get_save_to_sd();
        if archive_enabled && !*sd_archive_enabled && service.is_mounted() {
            sync_archives(service, sd_msg_archive, sd_contact_archive);
        }
        *sd_archive_enabled = archive_enabled;
        match service.poll() {
            SdEvent::Mounted => {
                on_sd_mounted(
                    ui,
                    service,
                    kv,
                    flash_fs,
                    emoji_registry,
                    market_rt,
                    launcher_apps,
                    battery_samples,
                    last_language,
                    last_theme_pack,
                    sd_msg_archive,
                    sd_contact_archive,
                    archive_enabled,
                );
            }
            SdEvent::Unreadable => {
                // A card is present but has no FAT volume. The Files app offers to format it.
                println!("Metis Mesh OS: microSD present but unreadable (needs format)");
                ui.set_sd_card_mounted(false);
                ui.set_sd_needs_format(true);
                publish_sd_usage(ui, None);
            }
            SdEvent::Removed => {
                println!("Metis Mesh OS: microSD removed");
                ui.set_sd_needs_format(false);
                sd_msg_archive.reset();
                sd_contact_archive.reset();
                ui.set_sd_card_mounted(false);
                publish_sd_usage(ui, None);
                market_rt.rescan_and_sync(ui, launcher_apps, flash_fs, kv, None);
            }
            SdEvent::NoChange => {}
        }
    }
    // Stamp AFTER poll() finishes so slow SD ops can never trigger back-to-back polls.
    *last_sd_poll = Instant::now();
}

fn sync_archives(
    service: &mut SdService<'_, '_>,
    sd_msg_archive: &mut SdAppendCursor,
    sd_contact_archive: &mut SdAppendCursor,
) {
    match sd_msg_archive.sync_mount(service) {
        Ok(n) => println!("Metis Mesh OS: SD message archive synced ({n} records)"),
        Err(e) => println!("Metis Mesh OS: SD message archive sync failed ({e:?})"),
    }
    match sd_contact_archive.sync_mount(service) {
        Ok(n) => println!("Metis Mesh OS: SD contact archive synced ({n} records)"),
        Err(e) => println!("Metis Mesh OS: SD contact archive sync failed ({e:?})"),
    }
}

fn publish_battery_history(ui: &MetisMeshWindow, samples: &[BatterySample]) {
    let summary = history::summarize(samples);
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

/// Loads `emoji.pack` from the card into PSRAM if none is active, and seeds the internal
/// flash cache when it is empty. Internal storage stays the source of truth: a different
/// SD pack never replaces the one already in /flash.
fn load_emoji_pack_from_sd(
    ui: &MetisMeshWindow,
    service: &mut SdService<'_, '_>,
    kv: &mut InternalFlash,
    flash_fs: &mut FlashFs,
    emoji_registry: &RefCell<EmojiRegistry>,
) {
    let Some(raw) = service.load_emoji_pack() else {
        if !emoji_registry.borrow().has_pack() {
            println!("Metis Mesh OS: no emoji.pack on flash or SD; using built-in emojis");
        }
        return;
    };
    let pack = match metis_mesh_core::emoji_pack::EmojiPack::from_bytes(raw) {
        Ok(pack) => pack,
        Err(e) => {
            println!("Metis Mesh OS: invalid emoji.pack on SD ({:?})", e);
            return;
        }
    };
    if peek_emoji_pack_flash(kv).is_none() {
        match save_emoji_pack_flash(kv, pack.as_bytes()) {
            Ok(info) => {
                println!(
                    "Metis Mesh OS: cached emoji.pack to internal flash ({} KB)",
                    info.len / 1024
                );
                publish_flash_usage(ui, flash_fs);
            }
            Err(e) => println!("Metis Mesh OS: could not cache emoji.pack to flash ({:?})", e),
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

/// Republishes installed language/theme pack lists and re-applies the active ones after
/// new packs were imported into /flash (SD hotplug or Market Wi‑Fi install).
pub(crate) fn refresh_installed_packs(
    ui: &MetisMeshWindow,
    flash_fs: &mut FlashFs,
    last_language: &str,
    last_theme_pack: &str,
) {
    publish_flash_usage(ui, flash_fs);
    let to_model = |names: Vec<alloc::string::String>| {
        ModelRc::new(VecModel::from(
            names
                .iter()
                .map(|n| SharedString::from(n.as_str()))
                .collect::<Vec<_>>(),
        ))
    };
    ui.set_installed_lang_packs(to_model(packs::list_lang_packs(flash_fs)));
    ui.set_installed_theme_packs(to_model(packs::list_theme_packs(flash_fs)));
    let active_lang = packs::load_lang_pack(flash_fs, last_language);
    apply_lang_pack(ui, active_lang.as_ref());
    let active_theme = packs::load_theme_pack(flash_fs, last_theme_pack);
    // Refresh palette only — do not clobber the user's Display background / wallpaper.
    apply_theme_pack(ui, active_theme.as_ref(), false);
}

/// Refresh wallpaper picker + image after Market wallpaper install (no SD required).
pub(crate) fn refresh_wallpapers_after_install(
    ui: &MetisMeshWindow,
    flash_fs: &mut FlashFs,
    mut sd: Option<&mut SdService<'_, '_>>,
) {
    crate::wallpapers::publish_wallpaper_models(ui, flash_fs, sd.as_deref_mut());
    crate::wallpapers::refresh_wallpaper_image(ui, flash_fs, sd.as_deref_mut());
}
