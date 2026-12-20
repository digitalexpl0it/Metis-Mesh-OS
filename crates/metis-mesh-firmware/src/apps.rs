//! Installable `.mapp` application storage manager and built-in starter app seeding.
//!
//! Storage policy (internal-first):
//! - Primary store: internal LittleFS `/flash/APPS/` (always available, no SD card required).
//! - Secondary store: microSD `/sd/APPS/` (optional; used for new installs when `save_to_sd`
//!   is enabled and SD is mounted, or when the user moves an app to SD in Metis Market).
//! - Sideload inbox: microSD `/sd/MARKET/` (user-copied `.MAP` / `.MAPP` bundles).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::mem;
use esp_println::println;
use metis_mesh_core::mapp::{self, perm, MappBundle, MappManifest};

use crate::flash_fs::FlashFs;
use crate::packs::{self, InstalledPack};
use crate::sd::SdService;

pub const APPS_DIR: &str = "APPS";
pub const MARKET_DIR: &str = "MARKET";
const SEEDED_MARKER: &str = "APPS/.SEEDED";

/// Ed25519 public key that Market / sideload `.mapp` installs must verify against.
/// Generate with `sign-firmware keygen` and rebuild sample apps with
/// `sign-firmware build-sample-apps --secret <FILE>`. Public half lives in
/// `keys/market_publisher.public`.
pub const MARKET_PUBLISHER_PUBLIC_KEY: Option<[u8; 32]> = Some([
    0x82, 0xe0, 0x70, 0xe6, 0xee, 0x5e, 0xf6, 0x40, 0xdc, 0xd8, 0x9c, 0x18, 0xec, 0x94, 0x1a,
    0x81, 0xe9, 0x0f, 0x5f, 0x9d, 0xe1, 0x3c, 0x49, 0x68, 0xc1, 0x3e, 0x4b, 0x5a, 0xde, 0x5b,
    0x9b, 0x76,
]);

/// Decode + require a valid publisher signature when [`MARKET_PUBLISHER_PUBLIC_KEY`] is set.
fn trusted_bundle(raw: &[u8]) -> Result<MappBundle, String> {
    let Some(pk) = MARKET_PUBLISHER_PUBLIC_KEY else {
        return Err(String::from(
            "Market signing key not configured — installs refused",
        ));
    };
    mapp::verify_signature(raw, &pk).map_err(|e| format!("Untrusted .mapp ({e:?})"))?;
    mapp::decode(raw).map_err(|e| format!("Invalid .mapp bundle: {e:?}"))
}

/// True when `new_perms` sets any bit that `old_perms` does not (capability raise).
fn permissions_raise(old_perms: u32, new_perms: u32) -> bool {
    (new_perms & !old_perms) != 0
}

// One static per blob. Seed migrations reference these so the bytes are not
// copied into flash a second time by a second `include_bytes!`.
const NODEDIAG_MAP: &[u8] = include_bytes!("../assets/packs/APPS/NODEDIAG.MAP");
const PINGTOOL_MAP: &[u8] = include_bytes!("../assets/packs/APPS/PINGTOOL.MAP");
const GPS_MAP: &[u8] = include_bytes!("../assets/packs/APPS/GPS.MAP");
const SPECTRUM_MAP: &[u8] = include_bytes!("../assets/packs/APPS/SPECTRUM.MAP");
const XFER_MAP: &[u8] = include_bytes!("../assets/packs/APPS/XFER.MAP");
const SIGNAL_MAP: &[u8] = include_bytes!("../assets/packs/APPS/SIGNAL.MAP");
const AIR_MAP: &[u8] = include_bytes!("../assets/packs/APPS/AIR.MAP");
const TERM_MAP: &[u8] = include_bytes!("../assets/packs/APPS/TERM.MAP");
const ADV_MAP: &[u8] = include_bytes!("../assets/packs/APPS/ADV.MAP");
const DISC_MAP: &[u8] = include_bytes!("../assets/packs/APPS/DISC.MAP");
const RF_MAP: &[u8] = include_bytes!("../assets/packs/APPS/RF.MAP");

const BUILTIN_APPS: &[(&str, &[u8])] = &[
    ("NODEDIAG.MAP", NODEDIAG_MAP),
    ("PINGTOOL.MAP", PINGTOOL_MAP),
    ("GPS.MAP", GPS_MAP),
    ("SPECTRUM.MAP", SPECTRUM_MAP),
    ("XFER.MAP", XFER_MAP),
    ("SIGNAL.MAP", SIGNAL_MAP),
    ("AIR.MAP", AIR_MAP),
    ("TERM.MAP", TERM_MAP),
    ("ADV.MAP", ADV_MAP),
    ("DISC.MAP", DISC_MAP),
    ("RF.MAP", RF_MAP),
];

/// Migrated system apps added in seed v2 (seeded once on upgrade from v1 without re-adding v1 apps).
const V2_MIGRATED_APPS: &[(&str, &[u8])] = &[
    ("GPS.MAP", GPS_MAP),
    ("SPECTRUM.MAP", SPECTRUM_MAP),
];

/// Migrated system apps added in seed v4: Contact Exchange (was the built-in
/// Transfer screen; the BLE engine stays in firmware, the screen is this app).
const V3_MIGRATED_APPS: &[(&str, &[u8])] = &[("XFER.MAP", XFER_MAP)];

/// Migrated system apps added in seed v5: Signal & Traffic (was the built-in
/// Signal screen; the counters and probe engine stay in firmware).
const V4_MIGRATED_APPS: &[(&str, &[u8])] = &[("SIGNAL.MAP", SIGNAL_MAP)];

/// Migrated system apps added in seed v7: Airtime (was the built-in Airtime
/// screen; AirtimeTracker stays in firmware, the screen is this app).
const V5_MIGRATED_APPS: &[(&str, &[u8])] = &[("AIR.MAP", AIR_MAP)];

/// Migrated system apps added in seed v8: Terminal (was the built-in Terminal
/// screen; handle_terminal stays in firmware, Market mounts TerminalView).
const V6_MIGRATED_APPS: &[(&str, &[u8])] = &[("TERM.MAP", TERM_MAP)];

/// Migrated system apps added in seed v9: Advertise + Discover (were built-in
/// screens; engines stay in firmware, Market mounts AdvertiseView / DiscoverView).
const V7_MIGRATED_APPS: &[(&str, &[u8])] = &[
    ("ADV.MAP", ADV_MAP),
    ("DISC.MAP", DISC_MAP),
];

/// New system app in seed v10: RF Doctor (engine in `rf_diag.rs`, API v7).
const V8_MIGRATED_APPS: &[(&str, &[u8])] = &[("RF.MAP", RF_MAP)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppLocation {
    Flash,
    Sd,
}

impl AppLocation {
    pub fn label(self) -> &'static str {
        match self {
            Self::Flash => "Flash",
            Self::Sd => "SD",
        }
    }
}

#[derive(Clone, Debug)]
pub struct InstalledApp {
    pub manifest: MappManifest,
    pub filename: String,
    pub location: AppLocation,
    pub size_bytes: usize,
}

#[derive(Clone, Debug)]
pub struct SideloadApp {
    pub manifest: MappManifest,
    pub filename: String,
    pub size_bytes: usize,
}

/// Seeds built-in starter `.mapp` bundles into `/flash/APPS/` once on first boot.
/// After `APPS/.SEEDED` is written, moving a starter app to `/sd/APPS/` or removing it
/// is preserved across reboots and firmware updates. Seed v10 adds RF Doctor, v9 Advertise + Discover;
/// v6 still refreshes an already-installed Spectrum bundle in place (a removed copy stays removed).
pub fn seed_builtin_apps(fs: &mut FlashFs) -> usize {
    let marker = fs.read(SEEDED_MARKER).ok().flatten();
    if marker.as_deref() == Some(b"v10") {
        return 0;
    }
    // Cumulative seeding: devices only receive the migrations they missed, so
    // apps a user deleted on purpose are never resurrected.
    let mut to_seed: Vec<(&str, &[u8])> = Vec::new();
    match marker.as_deref() {
        Some(b"v1") | Some(b"v2") => {
            to_seed.extend_from_slice(V2_MIGRATED_APPS);
            to_seed.extend_from_slice(V3_MIGRATED_APPS);
            to_seed.extend_from_slice(V4_MIGRATED_APPS);
            to_seed.extend_from_slice(V5_MIGRATED_APPS);
            to_seed.extend_from_slice(V6_MIGRATED_APPS);
            to_seed.extend_from_slice(V7_MIGRATED_APPS);
            to_seed.extend_from_slice(V8_MIGRATED_APPS);
        }
        Some(b"v3") => {
            to_seed.extend_from_slice(V3_MIGRATED_APPS);
            to_seed.extend_from_slice(V4_MIGRATED_APPS);
            to_seed.extend_from_slice(V5_MIGRATED_APPS);
            to_seed.extend_from_slice(V6_MIGRATED_APPS);
            to_seed.extend_from_slice(V7_MIGRATED_APPS);
            to_seed.extend_from_slice(V8_MIGRATED_APPS);
        }
        Some(b"v4") => {
            to_seed.extend_from_slice(V4_MIGRATED_APPS);
            to_seed.extend_from_slice(V5_MIGRATED_APPS);
            to_seed.extend_from_slice(V6_MIGRATED_APPS);
            to_seed.extend_from_slice(V7_MIGRATED_APPS);
            to_seed.extend_from_slice(V8_MIGRATED_APPS);
        }
        Some(b"v5") | Some(b"v6") => {
            to_seed.extend_from_slice(V5_MIGRATED_APPS);
            to_seed.extend_from_slice(V6_MIGRATED_APPS);
            to_seed.extend_from_slice(V7_MIGRATED_APPS);
            to_seed.extend_from_slice(V8_MIGRATED_APPS);
        }
        Some(b"v7") => {
            to_seed.extend_from_slice(V6_MIGRATED_APPS);
            to_seed.extend_from_slice(V7_MIGRATED_APPS);
            to_seed.extend_from_slice(V8_MIGRATED_APPS);
        }
        Some(b"v8") => {
            to_seed.extend_from_slice(V7_MIGRATED_APPS);
            to_seed.extend_from_slice(V8_MIGRATED_APPS);
        }
        Some(b"v9") => to_seed.extend_from_slice(V8_MIGRATED_APPS),
        _ => to_seed.extend_from_slice(BUILTIN_APPS),
    }
    let mut written = 0usize;
    let _ = fs.mkdir(APPS_DIR);
    for &(file, bytes) in &to_seed {
        let path = format!("{APPS_DIR}/{file}");
        if fs.read(&path).ok().flatten().as_deref() == Some(bytes) {
            continue;
        }
        match fs.write(&path, bytes) {
            Ok(()) => {
                written += 1;
                println!("apps: seeded built-in /flash/{path} ({} B)", bytes.len());
            }
            Err(e) => println!("apps: could not seed /flash/{path} ({e:?})"),
        }
    }
    // Replace an installed Spectrum app with this firmware's copy. Skip when
    // the file is absent so a user who removed it is not given it back.
    if let Some((_, bytes)) = BUILTIN_APPS.iter().find(|(name, _)| *name == "SPECTRUM.MAP") {
        let path = format!("{APPS_DIR}/SPECTRUM.MAP");
        if let Ok(Some(existing)) = fs.read(&path) {
            if existing.as_slice() != *bytes {
                match fs.write(&path, bytes) {
                    Ok(()) => {
                        written += 1;
                        println!("apps: updated /flash/{path} ({} B)", bytes.len());
                    }
                    Err(e) => println!("apps: could not update /flash/{path} ({e:?})"),
                }
            }
        }
    }
    let _ = fs.write(SEEDED_MARKER, b"v10");
    written
}

/// Lists all valid installed `.mapp` bundles, scanning `/flash/APPS/` first and
/// `/sd/APPS/` second. If an app ID exists in both, the internal `/flash` copy wins.
pub fn scan_installed(fs: &mut FlashFs, sd: Option<&mut SdService<'_, '_>>) -> Vec<InstalledApp> {
    let mut out: Vec<InstalledApp> = Vec::new();

    if let Ok(entries) = fs.list(APPS_DIR) {
        for e in entries {
            if e.is_dir || !is_mapp_filename(&e.name) {
                continue;
            }
            let path = format!("{APPS_DIR}/{}", e.name);
            let Ok(Some(raw)) = fs.read(&path) else { continue };
            match mapp::decode(&raw) {
                Ok(bundle) => {
                    if !out.iter().any(|a| a.manifest.id == bundle.manifest.id) {
                        out.push(InstalledApp {
                            manifest: bundle.manifest,
                            filename: e.name,
                            location: AppLocation::Flash,
                            size_bytes: raw.len(),
                        });
                    }
                }
                Err(err) => println!("apps: skipping invalid /flash/{path} ({err:?})"),
            }
        }
    }

    if let Some(sd) = sd {
        if sd.is_mounted() {
            if let Ok(files) = sd.list_dir(APPS_DIR) {
                for f in files {
                    if f.size == 0 || f.size as usize > mapp::MAX_MAPP_BYTES || !is_mapp_filename(&f.name) {
                        continue;
                    }
                    let path = format!("{APPS_DIR}/{}", f.name);
                    let Ok(Some(raw)) = sd.read_file(&path) else { continue };
                    match mapp::decode(&raw) {
                        Ok(bundle) => {
                            if !out.iter().any(|a| a.manifest.id == bundle.manifest.id) {
                                out.push(InstalledApp {
                                    manifest: bundle.manifest,
                                    filename: f.name,
                                    location: AppLocation::Sd,
                                    size_bytes: raw.len(),
                                });
                            }
                        }
                        Err(err) => println!("apps: skipping invalid /sd/{path} ({err:?})"),
                    }
                }
            }
        }
    }

    metis_mesh_core::small_sort::insertion_sort_by(&mut out, |a, b| a.manifest.name.cmp(&b.manifest.name));
    out
}

/// Lists valid `.MAP` / `.MAPP` bundles found in `/sd/MARKET/` ready to sideload.
pub fn scan_sd_sideloads(sd: Option<&mut SdService<'_, '_>>) -> Vec<SideloadApp> {
    let mut out = Vec::new();
    let Some(sd) = sd else { return out };
    if !sd.is_mounted() {
        return out;
    }
    let Ok(files) = sd.list_dir(MARKET_DIR) else { return out };
    for f in files {
        if f.size == 0 || f.size as usize > mapp::MAX_MAPP_BYTES || !is_mapp_filename(&f.name) {
            continue;
        }
        let path = format!("{MARKET_DIR}/{}", f.name);
        let Ok(Some(raw)) = sd.read_file(&path) else { continue };
        match mapp::decode(&raw) {
            Ok(bundle) => out.push(SideloadApp {
                manifest: bundle.manifest,
                filename: f.name,
                size_bytes: raw.len(),
            }),
            Err(err) => println!("apps: skipping invalid sideload /sd/{path} ({err:?})"),
        }
    }
    metis_mesh_core::small_sort::insertion_sort_by(&mut out, |a, b| a.manifest.name.cmp(&b.manifest.name));
    out
}

/// Reads and decodes an installed `.mapp` bundle from its backing store.
pub fn load_bundle(
    app: &InstalledApp,
    fs: &mut FlashFs,
    sd: Option<&mut SdService<'_, '_>>,
) -> Result<MappBundle, String> {
    let path = format!("{APPS_DIR}/{}", app.filename);
    let raw = match app.location {
        AppLocation::Flash => fs
            .read(&path)
            .map_err(|e| format!("flash read error: {e:?}"))?
            .ok_or_else(|| String::from("app file missing on /flash"))?,
        AppLocation::Sd => {
            let sd = sd.ok_or_else(|| String::from("SD unavailable"))?;
            if !sd.is_mounted() {
                return Err(String::from("microSD card not mounted"));
            }
            sd.read_file(&path)
                .map_err(|e| format!("SD read error: {e:?}"))?
                .ok_or_else(|| String::from("app file missing on /sd"))?
        }
    };
    trusted_bundle(&raw)
}

/// Installs a verified `.mapp` bundle from `/sd/MARKET/<filename>` into `/flash/APPS/`
/// (or `/sd/APPS/` when `save_to_sd` is enabled and SD is mounted).
pub fn install_sideload(
    filename: &str,
    save_to_sd: bool,
    fs: &mut FlashFs,
    sd: Option<&mut SdService<'_, '_>>,
) -> Result<String, String> {
    let sd = sd.ok_or_else(|| String::from("SD unavailable"))?;
    if !sd.is_mounted() {
        return Err(String::from("microSD card not mounted"));
    }
    let src_path = format!("{MARKET_DIR}/{filename}");
    let raw = sd
        .read_file(&src_path)
        .map_err(|e| format!("SD read failed: {e:?}"))?
        .ok_or_else(|| String::from("bundle not found in /sd/MARKET/"))?;
    let bundle = trusted_bundle(&raw)?;
    if let Some(why) = mapp::os_api_block_reason(bundle.manifest.min_os_api, "") {
        return Err(format!("{}: {why}", bundle.manifest.name));
    }

    if save_to_sd {
        let dst = format!("{APPS_DIR}/{filename}");
        sd.write_file(&dst, &raw)
            .map_err(|e| format!("SD install failed: {e:?}"))?;
        Ok(format!("Installed {} to SD", bundle.manifest.name))
    } else {
        let _ = fs.mkdir(APPS_DIR);
        let tmp = format!("{APPS_DIR}/INSTALL.TMP");
        let dst = format!("{APPS_DIR}/{filename}");
        fs.write(&tmp, &raw)
            .map_err(|e| format!("flash write failed: {e:?}"))?;
        let _ = fs.remove(&dst);
        fs.rename(&tmp, &dst)
            .map_err(|e| format!("flash commit failed: {e:?}"))?;
        Ok(format!("Installed {} to Flash", bundle.manifest.name))
    }
}

fn dispatch_market_download(
    file: &str,
    name: &str,
    ui: &metis_mesh_ui::MetisMeshWindow,
    verb: &str,
) {
    use slint::SharedString;
    // Always use the baked catalog origin — never trust JSON `base_url`.
    let url = mapp::market_download_url(file);
    if url.is_empty() {
        ui.set_market_syncing(false);
        ui.set_market_status_banner(SharedString::from("Invalid Market file path."));
        ui.set_market_status_is_error(true);
        return;
    }
    ui.set_market_syncing(true);
    ui.set_market_status_banner(SharedString::from(
        format!("{verb} {name}…").as_str(),
    ));
    ui.set_market_status_is_error(false);
    crate::wireless::send_cmd(crate::wireless::WirelessCmd::MarketDownload {
        file: String::from(file),
        url,
    });
}

fn commit_flash_app(fs: &mut FlashFs, filename: &str, raw: &[u8]) -> Result<(), String> {
    let _ = fs.mkdir(APPS_DIR);
    let tmp = format!("{APPS_DIR}/INSTALL.TMP");
    let dst = format!("{APPS_DIR}/{filename}");
    fs.write(&tmp, raw)
        .map_err(|e| format!("Flash write failed: {e:?}"))?;
    let _ = fs.remove(&dst);
    fs.rename(&tmp, &dst)
        .map_err(|e| format!("Flash commit failed: {e:?}"))
}

fn commit_sd_app(sd: &mut SdService<'_, '_>, filename: &str, raw: &[u8]) -> Result<(), String> {
    if !sd.is_mounted() {
        return Err(String::from("microSD card not mounted"));
    }
    let dst = format!("{APPS_DIR}/{filename}");
    sd.write_file(&dst, raw)
        .map_err(|e| format!("SD install failed: {e:?}"))
}

/// Validates a downloaded `.MAP` and writes it. An app that is already
/// installed is overwritten on the volume that holds the live copy (flash
/// wins when both exist). Save to SD applies only to a first install.
#[inline(never)]
pub fn install_downloaded_bundle(
    file: &str,
    raw: &[u8],
    save_to_sd: bool,
    fs: &mut FlashFs,
    mut sd: Option<&mut SdService<'_, '_>>,
    installed: &[InstalledApp],
) -> Result<String, String> {
    let bundle = trusted_bundle(raw)?;
    if let Some(why) = mapp::os_api_block_reason(bundle.manifest.min_os_api, "") {
        return Err(format!("{}: {why}", bundle.manifest.name));
    }
    let base = file.rsplit('/').next().unwrap_or(file).trim();
    if base.is_empty() || base.contains("..") {
        return Err(String::from("Invalid bundle filename"));
    }

    if let Some(existing) = installed.iter().find(|a| a.manifest.id == bundle.manifest.id) {
        // Silent auto-updates must not raise capabilities without consent UI.
        if permissions_raise(existing.manifest.permissions, bundle.manifest.permissions) {
            return Err(format!(
                "Update of {} raises permissions — install manually to confirm",
                bundle.manifest.name
            ));
        }
        let filename = existing.filename.as_str();
        return match existing.location {
            AppLocation::Flash => {
                commit_flash_app(fs, filename, raw)?;
                Ok(format!("Updated {} on Flash", bundle.manifest.name))
            }
            AppLocation::Sd => {
                let sd = sd.as_deref_mut().ok_or_else(|| String::from("microSD card not mounted"))?;
                commit_sd_app(sd, filename, raw)?;
                Ok(format!("Updated {} on SD", bundle.manifest.name))
            }
        };
    }

    let filename = base.to_ascii_uppercase();
    if save_to_sd {
        if let Some(sd) = sd.as_deref_mut() {
            if sd.is_mounted() {
                commit_sd_app(sd, &filename, raw)?;
                return Ok(format!("Installed {} to SD", bundle.manifest.name));
            }
        }
    }
    commit_flash_app(fs, &filename, raw)?;
    Ok(format!("Installed {} to Flash", bundle.manifest.name))
}

/// Removes an installed `.mapp` bundle from `/flash/APPS/` or `/sd/APPS/`.
pub fn remove_installed(
    app: &InstalledApp,
    fs: &mut FlashFs,
    sd: Option<&mut SdService<'_, '_>>,
) -> Result<String, String> {
    let path = format!("{APPS_DIR}/{}", app.filename);
    match app.location {
        AppLocation::Flash => {
            fs.remove(&path).map_err(|e| format!("flash remove failed: {e:?}"))?;
            Ok(format!("Removed {} from Flash", app.manifest.name))
        }
        AppLocation::Sd => {
            let sd = sd.ok_or_else(|| String::from("SD unavailable"))?;
            if !sd.is_mounted() {
                return Err(String::from("microSD card not mounted"));
            }
            sd.remove_file(&path).map_err(|e| format!("SD remove failed: {e:?}"))?;
            Ok(format!("Removed {} from SD", app.manifest.name))
        }
    }
}

/// Moves an installed `.mapp` bundle between `/flash/APPS/` and `/sd/APPS/`.
/// Writes and verifies the destination before removing the source.
pub fn move_installed(
    app: &InstalledApp,
    fs: &mut FlashFs,
    sd: Option<&mut SdService<'_, '_>>,
) -> Result<String, String> {
    let sd = sd.ok_or_else(|| String::from("SD unavailable"))?;
    if !sd.is_mounted() {
        return Err(String::from("microSD card required to move app"));
    }
    let path = format!("{APPS_DIR}/{}", app.filename);
    match app.location {
        AppLocation::Flash => {
            let raw = fs
                .read(&path)
                .map_err(|e| format!("flash read failed: {e:?}"))?
                .ok_or_else(|| String::from("source missing on /flash"))?;
            let _ = mapp::decode(&raw).map_err(|e| format!("source corrupt: {e:?}"))?;
            sd.write_file(&path, &raw)
                .map_err(|e| format!("SD write failed: {e:?}"))?;
            let _ = fs.remove(&path);
            Ok(format!("Moved {} to SD", app.manifest.name))
        }
        AppLocation::Sd => {
            let raw = sd
                .read_file(&path)
                .map_err(|e| format!("SD read failed: {e:?}"))?
                .ok_or_else(|| String::from("source missing on /sd"))?;
            let _ = mapp::decode(&raw).map_err(|e| format!("source corrupt: {e:?}"))?;
            let _ = fs.mkdir(APPS_DIR);
            let tmp = format!("{APPS_DIR}/MOVE.TMP");
            fs.write(&tmp, &raw)
                .map_err(|e| format!("flash write failed: {e:?}"))?;
            let _ = fs.remove(&path);
            fs.rename(&tmp, &path)
                .map_err(|e| format!("flash commit failed: {e:?}"))?;
            let _ = sd.remove_file(&path);
            Ok(format!("Moved {} to Flash", app.manifest.name))
        }
    }
}

pub fn format_size(bytes: usize) -> String {
    if bytes >= 1024 {
        format!("{}.{} KB", bytes / 1024, (bytes % 1024) * 10 / 1024)
    } else {
        format!("{bytes} B")
    }
}

pub enum MarketAction {
    /// Sync button: rescan local storage, then fetch the catalog (never installs).
    Refresh,
    /// Market opened: rescan local storage only (no network).
    RescanLocal,
    /// Updates button: install every queued update, one at a time.
    StartUpdates,
    /// Updates overlay Cancel: stop after the item in progress.
    CancelUpdates,
    Launch(String),
    Close,
    AppEvent(i32),
    /// TextField ↵: stash draft then run one tick with `action_id`.
    TextFieldSubmit { action_id: i32, text: String },
    InstallSideload(String),
    InstallOnline(String),
    Remove(String),
    Move(String),
    /// Market tab category filter selection ("All" or a catalog category).
    SetCategory(String),
}

pub struct MarketRuntime {
    pub installed: Vec<InstalledApp>,
    pub sideloads: Vec<SideloadApp>,
    /// Language/theme packs already on `/flash` (for Market list + version gates).
    pub installed_packs: Vec<InstalledPack>,
    pub catalog: Option<mapp::Catalog>,
    pub running: Option<(MappBundle, metis_mesh_core::mapp_vm::VmState, AppLocation)>,
    /// Selected Market tab category filter ("All" shows everything).
    pub category: String,
    /// Installed app/pack ids waiting for an in-place update, one download at a time.
    pub update_queue: Vec<String>,
    /// App/pack id whose download is already on the wire.
    pub update_inflight: Option<String>,
    pub updates_applied: u32,
    pub updates_failed: u32,
    /// True between the Updates button and the queue draining (or Cancel).
    pub updates_running: bool,
    /// Queue length when the run started (progress denominator).
    pub updates_total: u32,
    /// Catalog updates skipped because they need newer firmware.
    pub updates_blocked: u32,
    /// API v2 per-session app store (survives Market ticks while an app runs).
    pub app_store_kv: Vec<(String, String)>,
    pub app_store_id: String,
    pub app_log_path: String,
    pub app_log_lines: i32,
    pub app_log_disc_seen: Vec<String>,
    pub app_last_error: i32,
    pub app_last_error_str: String,
    /// Wardrive last probe mark (uptime secs + lat/lon e6); `uptime < 0` = never.
    pub ward_last_probe_uptime: i32,
    pub ward_last_lat_e6: i32,
    pub ward_last_lon_e6: i32,
    /// Last closed/open Wardrive CSV path (`/sd/...`) for consent upload.
    pub ward_last_log_path: String,
    /// Line count for [`Self::ward_last_log_path`] (includes header).
    pub ward_last_log_lines: i32,
    /// Armed consent upload sample count (`0` = idle).
    pub ward_upload_pending: i32,
    /// HTTPS POST in flight (toast on `HttpsPostDone`).
    pub ward_upload_busy: bool,
    /// Last TextField submit draft (consumed by `SYS_STR TEXTFIELD_VALUE`).
    pub app_textfield_draft: String,
    /// Sticky MSG thread for Market apps (`0` = #Public).
    pub msg_thread: u32,
}

impl MarketRuntime {
    #[inline(never)]
    pub fn new(
        fs: &mut FlashFs,
        kv: &mut crate::storage::InternalFlash,
        sd: Option<&mut SdService<'_, '_>>,
    ) -> Self {
        let (installed, sideloads) = match sd {
            Some(s) => (scan_installed(fs, Some(s)), scan_sd_sideloads(Some(s))),
            None => (scan_installed(fs, None), Vec::new()),
        };
        let installed_packs = packs::scan_installed_packs_with_emoji(fs, kv);
        Self {
            installed,
            sideloads,
            installed_packs,
            catalog: None,
            running: None,
            category: String::new(),
            update_queue: Vec::new(),
            update_inflight: None,
            updates_applied: 0,
            updates_failed: 0,
            updates_running: false,
            updates_total: 0,
            updates_blocked: 0,
            app_store_kv: Vec::new(),
            app_store_id: String::new(),
            app_log_path: String::new(),
            app_log_lines: 0,
            app_log_disc_seen: Vec::new(),
            app_last_error: 0,
            app_last_error_str: String::new(),
            ward_last_probe_uptime: -1,
            ward_last_lat_e6: 0,
            ward_last_lon_e6: 0,
            ward_last_log_path: String::new(),
            ward_last_log_lines: 0,
            ward_upload_pending: 0,
            ward_upload_busy: false,
            app_textfield_draft: String::new(),
            msg_thread: 0,
        }
    }

    fn find_installed_pack_for(&self, entry: &mapp::CatalogPackEntry) -> Option<&InstalledPack> {
        let base = entry.file.rsplit('/').next().unwrap_or(entry.file.as_str());
        self.installed_packs
            .iter()
            .find(|p| p.filename.eq_ignore_ascii_case(base))
    }

    /// Queue installed apps/packs whose catalog version is strictly newer. An SD
    /// app copy is skipped (and counted failed) when the card is not mounted, so
    /// a second copy is never written to flash. The in-flight id is left to
    /// finish and is not queued again.
    pub fn enqueue_newer_updates(&mut self, sd_mounted: bool) {
        if self.updates_running {
            return;
        }
        self.update_queue.clear();
        self.updates_applied = 0;
        self.updates_failed = 0;
        self.updates_blocked = 0;
        let Some(cat) = self.catalog.as_ref() else {
            return;
        };
        let mut ids: Vec<String> = Vec::new();
        for entry in &cat.apps {
            let Some(inst) = self.installed.iter().find(|i| i.manifest.id == entry.id) else {
                continue;
            };
            if !mapp::version_is_newer(&inst.manifest.version, &entry.version) {
                continue;
            }
            if self.update_inflight.as_deref() == Some(entry.id.as_str()) {
                continue;
            }
            // Keep the working version until the firmware catches up.
            if entry.block_reason().is_some() {
                self.updates_blocked = self.updates_blocked.saturating_add(1);
                continue;
            }
            if inst.location == AppLocation::Sd && !sd_mounted {
                self.updates_failed = self.updates_failed.saturating_add(1);
                continue;
            }
            ids.push(entry.id.clone());
        }
        for entry in &cat.packs {
            let Some(inst) = self.find_installed_pack_for(entry) else {
                continue;
            };
            let have = if inst.version.is_empty() {
                "0.0.0"
            } else {
                inst.version.as_str()
            };
            if !mapp::version_is_newer(have, &entry.version) {
                continue;
            }
            if self.update_inflight.as_deref() == Some(entry.id.as_str()) {
                continue;
            }
            ids.push(entry.id.clone());
        }
        self.update_queue = ids;
    }

    /// Pop the next queued update and start its download. Returns false when
    /// the queue is empty.
    pub fn begin_next_update(&mut self, ui: &metis_mesh_ui::MetisMeshWindow) -> bool {
        use slint::SharedString;
        if !self.updates_running {
            self.update_inflight = None;
            return false;
        }
        let (file, name) = loop {
            let Some(id) = self.update_queue.first().cloned() else {
                self.update_inflight = None;
                self.finish_updates(ui);
                return false;
            };
            self.update_queue.remove(0);
            if let Some(cat) = self.catalog.as_ref() {
                if let Some(entry) = cat.apps.iter().find(|e| e.id == id) {
                    self.update_inflight = Some(id);
                    break (entry.file.clone(), entry.name.clone());
                }
                if let Some(entry) = cat.packs.iter().find(|e| e.id == id) {
                    self.update_inflight = Some(id);
                    break (entry.file.clone(), entry.name.clone());
                }
            }
        };
        let total = self.updates_total.max(1);
        let index = total.saturating_sub(self.update_queue.len() as u32).max(1);
        ui.set_market_update_progress((index - 1) as f32 / total as f32);
        ui.set_market_update_status(SharedString::from(
            format!("Downloading {name} ({index} of {total})…").as_str(),
        ));
        dispatch_market_download(&file, &name, ui, "Updating");
        true
    }

    /// Updates button: runs the queue built by the last Sync. Returns false when
    /// there was nothing to start.
    pub fn start_updates(&mut self, ui: &metis_mesh_ui::MetisMeshWindow) -> bool {
        if self.updates_running || self.update_queue.is_empty() {
            return false;
        }
        self.updates_running = true;
        self.updates_total = self.update_queue.len() as u32;
        self.updates_applied = 0;
        self.updates_failed = 0;
        ui.set_market_updating(true);
        ui.set_market_update_progress(0.0);
        if !self.begin_next_update(ui) {
            return false;
        }
        true
    }

    /// Overlay Cancel: drops the rest of the queue. A download already on the wire
    /// finishes in the Wi-Fi task and is discarded when it arrives.
    pub fn cancel_updates(&mut self, ui: &metis_mesh_ui::MetisMeshWindow) {
        self.update_queue.clear();
        self.updates_running = false;
        ui.set_market_updating(false);
        ui.set_market_update_progress(0.0);
        ui.set_market_updates_available(0);
        ui.set_market_syncing(false);
    }

    /// Queue drained: closes the overlay. The banner summary is set by the caller.
    fn finish_updates(&mut self, ui: &metis_mesh_ui::MetisMeshWindow) {
        self.updates_running = false;
        ui.set_market_update_progress(1.0);
        ui.set_market_updating(false);
        ui.set_market_updates_available(0);
    }

    /// Mirrors the queue size onto the Updates button (after a Sync).
    pub fn publish_updates_available(&self, ui: &metis_mesh_ui::MetisMeshWindow) {
        if !self.updates_running {
            ui.set_market_updates_available(self.update_queue.len() as i32);
        }
    }

    /// True when `file` is the catalog path of the download currently in flight.
    pub fn download_is_inflight(&self, file: &str) -> bool {
        let Some(id) = self.update_inflight.as_deref() else {
            return false;
        };
        let Some(cat) = self.catalog.as_ref() else {
            return false;
        };
        if cat.apps.iter().any(|e| e.id == id && e.file == file) {
            return true;
        }
        cat.packs.iter().any(|e| e.id == id && e.file == file)
    }

    /// Looks up a catalog pack entry by download `file` path.
    pub fn catalog_pack_for_file(&self, file: &str) -> Option<&mapp::CatalogPackEntry> {
        self.catalog
            .as_ref()?
            .packs
            .iter()
            .find(|e| e.file == file)
    }

    /// Looks up a catalog app entry by download `file` path.
    pub fn catalog_app_for_file(&self, file: &str) -> Option<&mapp::CatalogEntry> {
        self.catalog
            .as_ref()?
            .apps
            .iter()
            .find(|e| e.file == file)
    }

    /// Expected content SHA-256 hex for a Market download path (app or pack).
    pub fn expected_sha256_for_file(&self, file: &str) -> Option<&str> {
        self.catalog_pack_for_file(file)
            .map(|e| e.sha256.as_str())
            .or_else(|| self.catalog_app_for_file(file).map(|e| e.sha256.as_str()))
    }

    pub fn update_already_scheduled(&self, app_id: &str) -> bool {
        self.update_inflight.as_deref() == Some(app_id)
            || (self.updates_running && self.update_queue.iter().any(|id| id == app_id))
    }

    #[inline(never)]
    pub fn sync_models(&self, ui: &metis_mesh_ui::MetisMeshWindow, sd_mounted: bool) {
        use slint::{ModelRc, SharedString, VecModel};
        let mut inst_items: Vec<metis_mesh_ui::MarketAppItem> = self
            .installed
            .iter()
            .map(|a| metis_mesh_ui::MarketAppItem {
                id: SharedString::from(a.manifest.id.as_str()),
                name: SharedString::from(a.manifest.name.as_str()),
                version: SharedString::from(a.manifest.version.as_str()),
                author: SharedString::from(a.manifest.author.as_str()),
                description: SharedString::from(a.manifest.description.as_str()),
                icon: SharedString::from(a.manifest.icon.as_str()),
                storage: SharedString::from(a.location.label()),
                size_label: SharedString::from(format_size(a.size_bytes).as_str()),
                installed: true,
                can_move: sd_mounted,
                needs: needs_label(a.manifest.min_os_api, ""),
            })
            .collect();
        for pack in self
            .installed_packs
            .iter()
            .filter(|p| p.kind == packs::PackKind::Emoji)
        {
            let ver = if pack.version.is_empty() {
                "—"
            } else {
                pack.version.as_str()
            };
            inst_items.push(metis_mesh_ui::MarketAppItem {
                id: SharedString::from("emoji.twemoji"),
                name: SharedString::from(pack.display_name.as_str()),
                version: SharedString::from(ver),
                author: SharedString::from("Metis"),
                description: SharedString::from(
                    "Full Twemoji set for chat bubbles and the emoji picker",
                ),
                icon: SharedString::from("emoji"),
                storage: SharedString::from("Flash"),
                size_label: SharedString::from("~1.0 MB"),
                installed: true,
                can_move: false,
                needs: SharedString::new(),
            });
        }
        // A bundle still sitting in /sd/MARKET/ is only "ready to install" until an app with the
        // same ID is installed; after that it is shown in the Installed list instead.
        let side_items: Vec<metis_mesh_ui::MarketAppItem> = self
            .sideloads
            .iter()
            .filter(|a| !self.installed.iter().any(|i| i.manifest.id == a.manifest.id))
            .map(|a| metis_mesh_ui::MarketAppItem {
                id: SharedString::from(a.filename.as_str()),
                name: SharedString::from(a.manifest.name.as_str()),
                version: SharedString::from(a.manifest.version.as_str()),
                author: SharedString::from(a.manifest.author.as_str()),
                description: SharedString::from(a.manifest.description.as_str()),
                icon: SharedString::from(a.manifest.icon.as_str()),
                storage: SharedString::from("SD File"),
                size_label: SharedString::from(format_size(a.size_bytes).as_str()),
                installed: false,
                can_move: false,
                needs: needs_label(a.manifest.min_os_api, ""),
            })
            .collect();
        ui.set_market_installed_apps(ModelRc::new(VecModel::from(inst_items)));
        ui.set_market_sideload_apps(ModelRc::new(VecModel::from(side_items)));

        // Hub tiles: "" = hub, Applications | Languages | Themes | Wallpapers | Emojis.
        let selected = match self.category.as_str() {
            "Applications" | "Languages" | "Themes" | "Wallpapers" | "Emojis" => {
                self.category.as_str()
            }
            _ => "",
        };
        ui.set_market_category(SharedString::from(selected));
        ui.set_market_categories(ModelRc::new(VecModel::<SharedString>::from(Vec::new())));

        let mut online_items: Vec<metis_mesh_ui::MarketAppItem> = Vec::new();
        if selected.is_empty() {
            // Hub: no online list until the user drills into a tile.
        } else if let Some(cat) = self.catalog.as_ref() {
            if selected == "Applications" {
                for entry in cat.apps.iter() {
                    let existing = self.installed.iter().find(|i| i.manifest.id == entry.id);
                    let storage_tag = match existing {
                        None => "Online",
                        Some(inst)
                            if metis_mesh_core::mapp::version_is_newer(
                                &inst.manifest.version,
                                &entry.version,
                            ) =>
                        {
                            "Update"
                        }
                        Some(_) => continue,
                    };
                    online_items.push(metis_mesh_ui::MarketAppItem {
                        id: SharedString::from(entry.id.as_str()),
                        name: SharedString::from(entry.name.as_str()),
                        version: SharedString::from(entry.version.as_str()),
                        author: SharedString::from(entry.author.as_str()),
                        description: SharedString::from(entry.description.as_str()),
                        icon: SharedString::from(entry.icon.as_str()),
                        storage: SharedString::from(storage_tag),
                        size_label: SharedString::from(format_size(entry.size as usize).as_str()),
                        installed: false,
                        can_move: false,
                        needs: needs_label(entry.min_os_api, &entry.min_firmware),
                    });
                }
            } else {
                for entry in cat.packs.iter().filter(|entry| entry.category_label() == selected) {
                    let existing = self.find_installed_pack_for(entry);
                    let storage_tag = match existing {
                        None => "Online",
                        Some(inst) => {
                            let have = if inst.version.is_empty() {
                                "0.0.0"
                            } else {
                                inst.version.as_str()
                            };
                            if metis_mesh_core::mapp::version_is_newer(have, &entry.version) {
                                "Update"
                            } else {
                                continue;
                            }
                        }
                    };
                    let icon = if entry.is_lang() {
                        "lang"
                    } else if entry.is_wallpaper() {
                        "files"
                    } else if entry.is_emoji() {
                        "emoji"
                    } else {
                        "theme"
                    };
                    online_items.push(metis_mesh_ui::MarketAppItem {
                        id: SharedString::from(entry.id.as_str()),
                        name: SharedString::from(entry.name.as_str()),
                        version: SharedString::from(entry.version.as_str()),
                        author: SharedString::from(entry.author.as_str()),
                        description: SharedString::from(entry.description.as_str()),
                        icon: SharedString::from(icon),
                        storage: SharedString::from(storage_tag),
                        size_label: SharedString::from(format_size(entry.size as usize).as_str()),
                        installed: false,
                        can_move: false,
                        needs: SharedString::new(),
                    });
                }
            }
        }
        ui.set_market_online_apps(ModelRc::new(VecModel::from(online_items)));
    }

    /// Rescans `/flash/APPS/`, `/sd/APPS/`, and `/sd/MARKET/`, then refreshes both the
    /// Market UI and the App Drawer. Called automatically on SD mount/removal.
    #[inline(never)]
    pub fn rescan_and_sync(
        &mut self,
        ui: &metis_mesh_ui::MetisMeshWindow,
        launcher_apps: &alloc::rc::Rc<core::cell::RefCell<Vec<metis_mesh_ui::AppShortcut>>>,
        fs: &mut FlashFs,
        kv: &mut crate::storage::InternalFlash,
        mut sd: Option<&mut SdService<'_, '_>>,
    ) {
        let sd_mounted = sd.as_ref().is_some_and(|s| s.is_mounted());
        self.installed = scan_installed(fs, sd.as_deref_mut());
        self.sideloads = scan_sd_sideloads(sd);
        self.installed_packs = packs::scan_installed_packs_with_emoji(fs, kv);
        self.sync_models(ui, sd_mounted);
        sync_drawer_apps(ui, launcher_apps, &self.installed);
        MARKET_LOCAL_DIRTY.store(false, core::sync::atomic::Ordering::Relaxed);
    }
}

/// Set until the first scan and whenever files change outside the Market (Files app rename or
/// delete, format), so the next Market open rescans storage. Market actions and SD hot-plug
/// rescan on their own; a full scan opens every app and pack on flash (over a second), so
/// opening the Market skips it otherwise.
static MARKET_LOCAL_DIRTY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// Flags installed apps and packs as possibly stale; see [`MARKET_LOCAL_DIRTY`].
pub fn request_market_rescan() {
    MARKET_LOCAL_DIRTY.store(true, core::sync::atomic::Ordering::Relaxed);
}

/// Whether storage changed outside the Market since the last scan.
pub fn market_rescan_requested() -> bool {
    MARKET_LOCAL_DIRTY.load(core::sync::atomic::Ordering::Relaxed)
}

/// Market card reason when this firmware can't run an app (empty when it can).
fn needs_label(min_os_api: u16, min_firmware: &str) -> slint::SharedString {
    mapp::os_api_block_reason(min_os_api, min_firmware)
        .map(|s| slint::SharedString::from(s.as_str()))
        .unwrap_or_default()
}

/// Banner text after the auto-update queue drains.
pub fn update_queue_summary(rt: &MarketRuntime) -> String {
    let applied = rt.updates_applied;
    let failed = rt.updates_failed;
    let mut msg = if failed == 0 {
        format!("Updated {applied} app(s)")
    } else if applied == 0 {
        format!("{failed} update(s) failed")
    } else {
        format!("Updated {applied} app(s), {failed} failed")
    };
    if rt.updates_blocked > 0 {
        msg.push_str(&format!(" · {} need newer firmware", rt.updates_blocked));
    }
    msg
}

const BUILTIN_APP_IDS: &[&str] = &[
    "chat", "contacts", "map", "mentions",
    "admin", "files", "market", "settings",
];

/// Merges installed `.mapp` apps into the App Drawer (and preserves Dock pins).
#[inline(never)]
pub fn sync_drawer_apps(
    ui: &metis_mesh_ui::MetisMeshWindow,
    launcher_apps: &alloc::rc::Rc<core::cell::RefCell<Vec<metis_mesh_ui::AppShortcut>>>,
    installed: &[InstalledApp],
) {
    use slint::{Color, ModelRc, SharedString, VecModel};

    let mut apps = launcher_apps.borrow_mut();
    let prev_pinned: Vec<String> = apps
        .iter()
        .filter(|a| a.pinned)
        .map(|a| String::from(a.id.as_str()))
        .collect();
    apps.retain(|a| BUILTIN_APP_IDS.contains(&a.id.as_str()));

    for app in installed {
        if BUILTIN_APP_IDS.contains(&app.manifest.id.as_str()) {
            continue;
        }
        let accent = match app.manifest.icon.as_str() {
            "signal" => Color::from_rgb_u8(0x22, 0xC5, 0x5E),
            "advertise" => Color::from_rgb_u8(0xF9, 0x73, 0x16),
            "gps" => Color::from_rgb_u8(0x34, 0xD3, 0x99),
            "discover" => Color::from_rgb_u8(0x2D, 0xD4, 0xBF),
            "spectrum" => Color::from_rgb_u8(0xEC, 0x48, 0x99),
            "airtime" => Color::from_rgb_u8(0x81, 0x8C, 0xF8),
            "rf_doctor" => Color::from_rgb_u8(0xF4, 0x3F, 0x5E),
            "terminal" => Color::from_rgb_u8(0x38, 0xBD, 0xF8),
            _ => Color::from_rgb_u8(0x38, 0xBD, 0xF8),
        };
        let pinned = prev_pinned.iter().any(|p| p == &app.manifest.id);
        apps.push(metis_mesh_ui::AppShortcut {
            id: SharedString::from(app.manifest.id.as_str()),
            label: SharedString::from(app.manifest.name.as_str()),
            glyph: SharedString::from(app.manifest.icon.as_str()),
            accent,
            badge: 0,
            pinned,
        });
    }

    let pinned: Vec<metis_mesh_ui::AppShortcut> = apps
        .iter()
        .filter(|a| a.pinned)
        .take(8)
        .cloned()
        .collect();
    ui.set_pinned_count(pinned.len() as i32);
    ui.set_pinned_apps(ModelRc::new(VecModel::from(pinned)));
    ui.set_apps(ModelRc::new(VecModel::from(apps.clone())));
}

pub struct HostTelemetry {
    pub node_name: String,
    pub pubkey_short: String,
    pub lora_freq: String,
    pub lora_rssi: i32,
    pub lora_snr_x10: i32,
    pub lora_noise_floor_dbm: i32,
    pub lora_peak_dbm: i32,
    pub lora_busy_pct: i32,
    pub lora_spectrum_path: String,
    pub battery_pct: i32,
    pub battery_mv: i32,
    pub uptime_secs: i32,
    pub contacts_count: i32,
    pub messages_count: i32,
    pub gps_has_fix: bool,
    pub gps_sats: i32,
    pub gps_lat_e6: i32,
    pub gps_lon_e6: i32,
    pub gps_fix_type: String,
    pub gps_hdop_str: String,
    pub gps_lat_str: String,
    pub gps_lon_str: String,
    pub gps_alt_str: String,
    pub gps_speed_str: String,
    pub gps_heading_str: String,
    pub gps_sky_summary: String,
    pub requested_advert: bool,
    // Contact Exchange snapshot (filled from the transfer engine each tick).
    pub xfer_status: String,
    /// (display name, detail e.g. "-62 dBm") per nearby receiver, capped by the caller.
    pub xfer_peers: Vec<(String, String)>,
    pub xfer_countdown: i32,
    pub xfer_bt_on: bool,
    pub xfer_has_incoming: bool,
    pub xfer_incoming_name: String,
    pub xfer_incoming_detail: String,
    // Contact Exchange intents raised by the app (drained by the main loop).
    pub xfer_scan: bool,
    pub xfer_send_to: Option<i32>,
    pub xfer_decide: Option<bool>,
    pub xfer_enable_bt: bool,
    pub xfer_mode_send: Option<bool>,
    // Signal & Traffic snapshot (session counters + Settings-backed probe config).
    pub sig_bars: i32,
    pub sig_snr_str: String,
    pub sig_heard: i32,
    pub sig_sent_flood: i32,
    pub sig_sent_direct: i32,
    pub sig_recv_flood: i32,
    pub sig_recv_direct: i32,
    pub sig_auto_discover: bool,
    pub sig_poll_mins: i32,
    // Signal & Traffic intents raised by the app (drained by the main loop).
    pub sig_probe: bool,
    pub sig_set_auto: Option<bool>,
    pub sig_set_poll: Option<i32>,
    // Swept spectrum snapshot (filled from the sweep engine each tick).
    pub spec_scanning: bool,
    pub spec_width: i32,
    pub spec_view: i32,
    pub spec_status: String,
    pub spec_peak_str: String,
    pub spec_axis_l: String,
    pub spec_axis_c: String,
    pub spec_axis_r: String,
    /// Host-rendered trace + waterfall raster injected into the app's
    /// waterfall widget (the VM carries labels only).
    pub spec_waterfall_img: Option<slint::Image>,
    // Swept spectrum intents raised by the app (drained by the main loop).
    pub spec_scan_toggle: bool,
    pub spec_set_width: Option<i32>,
    pub spec_set_view: Option<i32>,
    // Airtime / duty-cycle snapshot (filled from AirtimeTracker each tick).
    pub air_high_load: bool,
    pub air_has_errors: bool,
    pub air_avg_str: String,
    pub air_peak_str: String,
    pub air_tx_str: String,
    pub air_rx_str: String,
    pub air_budget_str: String,
    pub air_budget_tx_str: String,
    pub air_budget_rx_str: String,
    pub air_budget_err_str: String,
    pub air_status_str: String,
    pub air_split_str: String,
    pub air_graph_path: String,
    // API v2 host state / intents.
    pub last_error: i32,
    pub last_error_str: String,
    pub store_kv: Vec<(String, String)>,
    pub store_put: Option<(String, String)>,
    pub store_del: Option<String>,
    pub log_path: String,
    pub log_lines: i32,
    pub log_open: Option<String>,
    pub log_append: Option<String>,
    pub log_close: bool,
    pub disc_count: i32,
    pub disc_scanning: bool,
    pub disc_secs_left: i32,
    /// Packed field lookups answered from these parallel arrays (index-aligned).
    pub disc_rssi: Vec<i32>,
    pub disc_snr_x10: Vec<i32>,
    pub disc_remote_snr_x10: Vec<i32>,
    pub disc_role: Vec<i32>,
    pub disc_favorite: Vec<i32>,
    pub disc_saved: Vec<i32>,
    pub disc_name: Vec<String>,
    pub disc_route: Vec<String>,
    pub disc_pubkey8: Vec<String>,
    pub disc_role_label: Vec<String>,
    pub disc_scan_now: bool,
    pub disc_set_filter: Option<bool>,
    pub advert_mode_zero_hop: Option<bool>,
    // API v2.2 contacts list (heard_contacts snapshot).
    pub contact_role: Vec<i32>,
    pub contact_favorite: Vec<i32>,
    pub contact_saved: Vec<i32>,
    pub contact_claimed: Vec<i32>,
    pub contact_rssi: Vec<i32>,
    pub contact_snr_x10: Vec<i32>,
    pub contact_hops: Vec<i32>,
    pub contact_last_seen: Vec<i32>,
    pub contact_has_loc: Vec<i32>,
    pub contact_lat_e6: Vec<i32>,
    pub contact_lon_e6: Vec<i32>,
    pub contact_name: Vec<String>,
    pub contact_pubkey8: Vec<String>,
    pub contact_role_label: Vec<String>,
    // API v2.2+ messages (selected thread via `msg_thread`).
    pub msg_outgoing: Vec<i32>,
    pub msg_tx_ok: Vec<i32>,
    pub msg_hops: Vec<i32>,
    pub msg_rssi: Vec<i32>,
    pub msg_snr_x10: Vec<i32>,
    pub msg_timestamp_s: Vec<i32>,
    pub msg_mention: Vec<i32>,
    pub msg_sender: Vec<String>,
    pub msg_body: Vec<String>,
    pub msg_time_label: Vec<String>,
    pub msg_channel_tag: Vec<String>,
    /// Sticky message thread (`0` = #Public). Validated on `MSG_SET_THREAD`.
    pub msg_thread: u32,
    pub msg_set_thread: Option<i32>,
    // API v2.4 joined channels (excludes #Public).
    pub chan_ids: Vec<i32>,
    pub chan_names: Vec<String>,
    // API v2.2 packet ring.
    pub pkt_count: i32,
    pub pkt_kind: Vec<i32>,
    pub pkt_rssi: Vec<i32>,
    pub pkt_snr_x10: Vec<i32>,
    pub pkt_hops: Vec<i32>,
    pub pkt_unix: Vec<i32>,
    pub pkt_payload_type: Vec<i32>,
    pub pkt_route: Vec<i32>,
    pub pkt_name: Vec<String>,
    pub pkt_pubkey8: Vec<String>,
    pub pkt_detail: Vec<String>,
    pub gps_alt_m: i32,
    pub gps_speed_x10: i32,
    pub gps_heading_deg: i32,
    /// Wall-clock / GNSS Unix seconds for CSV timestamps (`0` if unknown).
    pub unix_secs: i32,
    pub sd_mounted: bool,
    pub battery_saver: bool,
    /// Queue Discover indices to append as Wardrive CSV rows (deduped by pubkey8).
    pub log_append_disc: Option<i32>,
    /// Pubkeys already written to the open log this session.
    pub log_disc_seen: Vec<String>,
    pub map_trail_clear: bool,
    /// Pending trail push: (lat_e6, lon_e6, accent_rgb888).
    pub map_trail_push: Option<(i32, i32, i32)>,
    pub open_maps: bool,
    /// Consent HTTPS upload: arm confirm (NETWORK_UPLOAD).
    pub network_upload_request: bool,
    /// Consent HTTPS upload: user confirmed — host should POST.
    pub network_upload_confirm: bool,
    /// Consent HTTPS upload: user cancelled confirm.
    pub network_upload_cancel: bool,
    /// Sample count while confirm is armed (mirrors MarketRuntime).
    pub ward_upload_pending: i32,
    pub ward_last_probe_uptime: i32,
    pub ward_last_lat_e6: i32,
    pub ward_last_lon_e6: i32,
    /// TextField draft for `TEXTFIELD_VALUE` (cleared on read).
    pub textfield_draft: String,
    // API v2.3 file xfer (`perm::BLE_XFER`).
    pub fxfer_state: i32,
    pub fxfer_pct: i32,
    pub fxfer_bytes: i32,
    pub fxfer_peer_count: i32,
    pub fxfer_bt_on: bool,
    pub fxfer_consent_pending: bool,
    pub fxfer_status: String,
    pub fxfer_file_name: String,
    pub fxfer_last_error: String,
    pub fxfer_peer_names: Vec<String>,
    pub fxfer_enable_bt: bool,
    pub fxfer_scan: bool,
    pub fxfer_recv_start: bool,
    pub fxfer_recv_stop: bool,
    pub fxfer_cancel: bool,
    pub fxfer_send_to: Option<i32>,
    pub fxfer_set_path: Option<String>,
    // API v7 RF Doctor: engine snapshot (swapped in, not copied) + app intents.
    pub rfd: metis_mesh_core::rf_diag::RfdSnapshot,
    pub rfd_selftest: bool,
    pub rfd_abort: bool,
    pub rfd_apply: Option<i32>,
}

impl Default for HostTelemetry {
    fn default() -> Self {
        Self {
            node_name: String::new(),
            pubkey_short: String::new(),
            lora_freq: String::new(),
            lora_rssi: 0,
            lora_snr_x10: 0,
            lora_noise_floor_dbm: 0,
            lora_peak_dbm: 0,
            lora_busy_pct: 0,
            lora_spectrum_path: String::new(),
            battery_pct: 0,
            battery_mv: 0,
            uptime_secs: 0,
            contacts_count: 0,
            messages_count: 0,
            gps_has_fix: false,
            gps_sats: 0,
            gps_lat_e6: 0,
            gps_lon_e6: 0,
            gps_fix_type: String::new(),
            gps_hdop_str: String::new(),
            gps_lat_str: String::new(),
            gps_lon_str: String::new(),
            gps_alt_str: String::new(),
            gps_speed_str: String::new(),
            gps_heading_str: String::new(),
            gps_sky_summary: String::new(),
            requested_advert: false,
            xfer_status: String::new(),
            xfer_peers: Vec::new(),
            xfer_countdown: 0,
            xfer_bt_on: false,
            xfer_has_incoming: false,
            xfer_incoming_name: String::new(),
            xfer_incoming_detail: String::new(),
            xfer_scan: false,
            xfer_send_to: None,
            xfer_decide: None,
            xfer_enable_bt: false,
            xfer_mode_send: None,
            sig_bars: 0,
            sig_snr_str: String::new(),
            sig_heard: 0,
            sig_sent_flood: 0,
            sig_sent_direct: 0,
            sig_recv_flood: 0,
            sig_recv_direct: 0,
            sig_auto_discover: false,
            sig_poll_mins: 5,
            sig_probe: false,
            sig_set_auto: None,
            sig_set_poll: None,
            spec_scanning: false,
            spec_width: 0,
            spec_view: 0,
            spec_status: String::new(),
            spec_peak_str: String::new(),
            spec_axis_l: String::new(),
            spec_axis_c: String::new(),
            spec_axis_r: String::new(),
            spec_waterfall_img: None,
            spec_scan_toggle: false,
            spec_set_width: None,
            spec_set_view: None,
            air_high_load: false,
            air_has_errors: false,
            air_avg_str: String::new(),
            air_peak_str: String::new(),
            air_tx_str: String::new(),
            air_rx_str: String::new(),
            air_budget_str: String::new(),
            air_budget_tx_str: String::new(),
            air_budget_rx_str: String::new(),
            air_budget_err_str: String::new(),
            air_status_str: String::new(),
            air_split_str: String::new(),
            air_graph_path: String::new(),
            last_error: 0,
            last_error_str: String::new(),
            store_kv: Vec::new(),
            store_put: None,
            store_del: None,
            log_path: String::new(),
            log_lines: 0,
            log_open: None,
            log_append: None,
            log_close: false,
            disc_count: 0,
            disc_scanning: false,
            disc_secs_left: 0,
            disc_rssi: Vec::new(),
            disc_snr_x10: Vec::new(),
            disc_remote_snr_x10: Vec::new(),
            disc_role: Vec::new(),
            disc_favorite: Vec::new(),
            disc_saved: Vec::new(),
            disc_name: Vec::new(),
            disc_route: Vec::new(),
            disc_pubkey8: Vec::new(),
            disc_role_label: Vec::new(),
            disc_scan_now: false,
            disc_set_filter: None,
            advert_mode_zero_hop: None,
            contact_role: Vec::new(),
            contact_favorite: Vec::new(),
            contact_saved: Vec::new(),
            contact_claimed: Vec::new(),
            contact_rssi: Vec::new(),
            contact_snr_x10: Vec::new(),
            contact_hops: Vec::new(),
            contact_last_seen: Vec::new(),
            contact_has_loc: Vec::new(),
            contact_lat_e6: Vec::new(),
            contact_lon_e6: Vec::new(),
            contact_name: Vec::new(),
            contact_pubkey8: Vec::new(),
            contact_role_label: Vec::new(),
            msg_outgoing: Vec::new(),
            msg_tx_ok: Vec::new(),
            msg_hops: Vec::new(),
            msg_rssi: Vec::new(),
            msg_snr_x10: Vec::new(),
            msg_timestamp_s: Vec::new(),
            msg_mention: Vec::new(),
            msg_sender: Vec::new(),
            msg_body: Vec::new(),
            msg_time_label: Vec::new(),
            msg_channel_tag: Vec::new(),
            msg_thread: 0,
            msg_set_thread: None,
            chan_ids: Vec::new(),
            chan_names: Vec::new(),
            pkt_count: 0,
            pkt_kind: Vec::new(),
            pkt_rssi: Vec::new(),
            pkt_snr_x10: Vec::new(),
            pkt_hops: Vec::new(),
            pkt_unix: Vec::new(),
            pkt_payload_type: Vec::new(),
            pkt_route: Vec::new(),
            pkt_name: Vec::new(),
            pkt_pubkey8: Vec::new(),
            pkt_detail: Vec::new(),
            gps_alt_m: 0,
            gps_speed_x10: 0,
            gps_heading_deg: -1,
            unix_secs: 0,
            sd_mounted: false,
            battery_saver: false,
            log_append_disc: None,
            log_disc_seen: Vec::new(),
            map_trail_clear: false,
            map_trail_push: None,
            open_maps: false,
            network_upload_request: false,
            network_upload_confirm: false,
            network_upload_cancel: false,
            ward_upload_pending: 0,
            ward_last_probe_uptime: -1,
            ward_last_lat_e6: 0,
            ward_last_lon_e6: 0,
            textfield_draft: String::new(),
            fxfer_state: 0,
            fxfer_pct: 0,
            fxfer_bytes: 0,
            fxfer_peer_count: 0,
            fxfer_bt_on: false,
            fxfer_consent_pending: false,
            fxfer_status: String::new(),
            fxfer_file_name: String::new(),
            fxfer_last_error: String::new(),
            fxfer_peer_names: Vec::new(),
            fxfer_enable_bt: false,
            fxfer_scan: false,
            fxfer_recv_start: false,
            fxfer_recv_stop: false,
            fxfer_cancel: false,
            fxfer_send_to: None,
            fxfer_set_path: None,
            rfd: metis_mesh_core::rf_diag::RfdSnapshot::default(),
            rfd_selftest: false,
            rfd_abort: false,
            rfd_apply: None,
        }
    }
}

impl metis_mesh_core::mapp_vm::HostContext for HostTelemetry {
    fn node_name(&self) -> &str { &self.node_name }
    fn public_key_short(&self) -> &str { &self.pubkey_short }
    fn battery_pct(&self) -> i32 { self.battery_pct }
    fn battery_mv(&self) -> i32 { self.battery_mv }
    fn uptime_secs(&self) -> i32 { self.uptime_secs }
    fn lora_freq_mhz(&self) -> &str { &self.lora_freq }
    fn lora_preset(&self) -> &str { &self.lora_freq }
    fn lora_rssi(&self) -> i32 { self.lora_rssi }
    fn lora_snr_x10(&self) -> i32 { self.lora_snr_x10 }
    fn lora_noise_floor_dbm(&self) -> i32 { self.lora_noise_floor_dbm }
    fn lora_peak_dbm(&self) -> i32 { self.lora_peak_dbm }
    fn lora_busy_pct(&self) -> i32 { self.lora_busy_pct }
    fn lora_spectrum_path(&self) -> &str { &self.lora_spectrum_path }
    fn contacts_count(&self) -> i32 { self.contacts_count }
    fn messages_count(&self) -> i32 { self.messages_count }
    fn gps_has_fix(&self) -> bool { self.gps_has_fix }
    fn gps_sats(&self) -> i32 { self.gps_sats }
    fn gps_lat_e6(&self) -> i32 { self.gps_lat_e6 }
    fn gps_lon_e6(&self) -> i32 { self.gps_lon_e6 }
    fn gps_fix_type(&self) -> &str { &self.gps_fix_type }
    fn gps_hdop_str(&self) -> &str { &self.gps_hdop_str }
    fn gps_lat_str(&self) -> &str { &self.gps_lat_str }
    fn gps_lon_str(&self) -> &str { &self.gps_lon_str }
    fn gps_alt_str(&self) -> &str { &self.gps_alt_str }
    fn gps_speed_str(&self) -> &str { &self.gps_speed_str }
    fn gps_heading_str(&self) -> &str { &self.gps_heading_str }
    fn gps_sky_summary(&self) -> &str { &self.gps_sky_summary }
    fn xfer_status(&self) -> &str { &self.xfer_status }
    fn xfer_peer_count(&self) -> i32 { self.xfer_peers.len() as i32 }
    fn xfer_peer_name(&self, idx: i32) -> &str {
        usize::try_from(idx)
            .ok()
            .and_then(|i| self.xfer_peers.get(i))
            .map_or("", |(name, _)| name.as_str())
    }
    fn xfer_peer_detail(&self, idx: i32) -> &str {
        usize::try_from(idx)
            .ok()
            .and_then(|i| self.xfer_peers.get(i))
            .map_or("", |(_, detail)| detail.as_str())
    }
    fn xfer_countdown(&self) -> i32 { self.xfer_countdown }
    fn xfer_bt_on(&self) -> bool { self.xfer_bt_on }
    fn xfer_has_incoming(&self) -> bool { self.xfer_has_incoming }
    fn xfer_incoming_name(&self) -> &str { &self.xfer_incoming_name }
    fn xfer_incoming_detail(&self) -> &str { &self.xfer_incoming_detail }
    fn on_xfer_scan(&mut self) { self.xfer_scan = true; }
    fn on_xfer_send_to(&mut self, idx: i32) { self.xfer_send_to = Some(idx); }
    fn on_xfer_decide(&mut self, accept: bool) { self.xfer_decide = Some(accept); }
    fn on_xfer_enable_bt(&mut self) { self.xfer_enable_bt = true; }
    fn on_xfer_set_mode(&mut self, send: bool) { self.xfer_mode_send = Some(send); }
    fn sig_bars(&self) -> i32 { self.sig_bars }
    fn sig_snr_str(&self) -> &str { &self.sig_snr_str }
    fn sig_heard(&self) -> i32 { self.sig_heard }
    fn sig_sent_flood(&self) -> i32 { self.sig_sent_flood }
    fn sig_sent_direct(&self) -> i32 { self.sig_sent_direct }
    fn sig_recv_flood(&self) -> i32 { self.sig_recv_flood }
    fn sig_recv_direct(&self) -> i32 { self.sig_recv_direct }
    fn sig_auto_discover(&self) -> bool { self.sig_auto_discover }
    fn sig_poll_mins(&self) -> i32 { self.sig_poll_mins }
    fn on_sig_probe(&mut self) { self.sig_probe = true; }
    fn on_sig_set_auto(&mut self, on: bool) { self.sig_set_auto = Some(on); }
    fn on_sig_set_poll(&mut self, mins: i32) { self.sig_set_poll = Some(mins); }
    fn spec_scanning(&self) -> bool { self.spec_scanning }
    fn spec_width(&self) -> i32 { self.spec_width }
    fn spec_view(&self) -> i32 { self.spec_view }
    fn spec_status(&self) -> &str { &self.spec_status }
    fn spec_peak_str(&self) -> &str { &self.spec_peak_str }
    fn spec_axis_l(&self) -> &str { &self.spec_axis_l }
    fn spec_axis_c(&self) -> &str { &self.spec_axis_c }
    fn spec_axis_r(&self) -> &str { &self.spec_axis_r }
    fn on_spec_scan_toggle(&mut self) { self.spec_scan_toggle = true; }
    fn on_spec_set_width(&mut self, width: i32) { self.spec_set_width = Some(width); }
    fn on_spec_set_view(&mut self, view: i32) { self.spec_set_view = Some(view); }
    fn air_high_load(&self) -> bool { self.air_high_load }
    fn air_has_errors(&self) -> bool { self.air_has_errors }
    fn air_avg_str(&self) -> &str { &self.air_avg_str }
    fn air_peak_str(&self) -> &str { &self.air_peak_str }
    fn air_tx_str(&self) -> &str { &self.air_tx_str }
    fn air_rx_str(&self) -> &str { &self.air_rx_str }
    fn air_budget_str(&self) -> &str { &self.air_budget_str }
    fn air_budget_tx_str(&self) -> &str { &self.air_budget_tx_str }
    fn air_budget_rx_str(&self) -> &str { &self.air_budget_rx_str }
    fn air_budget_err_str(&self) -> &str { &self.air_budget_err_str }
    fn air_status_str(&self) -> &str { &self.air_status_str }
    fn air_split_str(&self) -> &str { &self.air_split_str }
    fn air_graph_path(&self) -> &str { &self.air_graph_path }
    fn on_play_chime(&mut self) {
        crate::audio::play(metis_mesh_core::audio::Cue::ChannelMessage);
    }
    fn on_send_advert(&mut self) {
        self.requested_advert = true;
    }
    fn last_error(&self) -> i32 { self.last_error }
    fn last_error_str(&self) -> &str { &self.last_error_str }
    fn store_used(&self) -> i32 {
        self.store_kv.iter().map(|(k, v)| (k.len() + v.len()) as i32).sum()
    }
    fn store_quota(&self) -> i32 { metis_mesh_core::mapp_vm::STORE_QUOTA_BYTES }
    fn store_get(&self, key: &str) -> &str {
        self.store_kv
            .iter()
            .find(|(k, _)| k == key)
            .map_or("", |(_, v)| v.as_str())
    }
    fn log_lines(&self) -> i32 { self.log_lines }
    fn log_path(&self) -> &str { &self.log_path }
    fn disc_count(&self) -> i32 { self.disc_count }
    fn disc_scanning(&self) -> bool { self.disc_scanning }
    fn disc_secs_left(&self) -> i32 { self.disc_secs_left }
    fn disc_i32_at(&self, packed: i32) -> i32 {
        let field = (packed >> 16) & 0xFFFF;
        let idx = (packed & 0xFFFF) as usize;
        match field {
            0 => self.disc_rssi.get(idx).copied().unwrap_or(0),
            1 => self.disc_snr_x10.get(idx).copied().unwrap_or(0),
            2 => self.disc_role.get(idx).copied().unwrap_or(0),
            3 => self.disc_favorite.get(idx).copied().unwrap_or(0),
            4 => self.disc_saved.get(idx).copied().unwrap_or(0),
            5 => self.disc_remote_snr_x10.get(idx).copied().unwrap_or(0),
            _ => 0,
        }
    }
    fn disc_str_at(&self, packed: i32) -> &str {
        let field = (packed >> 16) & 0xFFFF;
        let idx = (packed & 0xFFFF) as usize;
        match field {
            0 => self.disc_name.get(idx).map_or("", |s| s.as_str()),
            1 => self.disc_route.get(idx).map_or("", |s| s.as_str()),
            2 => self.disc_pubkey8.get(idx).map_or("", |s| s.as_str()),
            3 => self.disc_role_label.get(idx).map_or("", |s| s.as_str()),
            _ => "",
        }
    }
    fn contact_i32_at(&self, packed: i32) -> i32 {
        let field = (packed >> 16) & 0xFFFF;
        let idx = (packed & 0xFFFF) as usize;
        match field {
            0 => self.contact_role.get(idx).copied().unwrap_or(0),
            1 => self.contact_favorite.get(idx).copied().unwrap_or(0),
            2 => self.contact_saved.get(idx).copied().unwrap_or(0),
            3 => self.contact_claimed.get(idx).copied().unwrap_or(0),
            4 => self.contact_rssi.get(idx).copied().unwrap_or(0),
            5 => self.contact_snr_x10.get(idx).copied().unwrap_or(0),
            6 => self.contact_hops.get(idx).copied().unwrap_or(0),
            7 => self.contact_last_seen.get(idx).copied().unwrap_or(0),
            8 => self.contact_has_loc.get(idx).copied().unwrap_or(0),
            9 => self.contact_lat_e6.get(idx).copied().unwrap_or(0),
            10 => self.contact_lon_e6.get(idx).copied().unwrap_or(0),
            _ => 0,
        }
    }
    fn contact_str_at(&self, packed: i32) -> &str {
        let field = (packed >> 16) & 0xFFFF;
        let idx = (packed & 0xFFFF) as usize;
        match field {
            0 => self.contact_name.get(idx).map_or("", |s| s.as_str()),
            1 => self.contact_pubkey8.get(idx).map_or("", |s| s.as_str()),
            2 => self.contact_role_label.get(idx).map_or("", |s| s.as_str()),
            _ => "",
        }
    }
    fn msg_i32_at(&self, packed: i32) -> i32 {
        let field = (packed >> 16) & 0xFFFF;
        let idx = (packed & 0xFFFF) as usize;
        match field {
            0 => self.msg_outgoing.get(idx).copied().unwrap_or(0),
            1 => self.msg_tx_ok.get(idx).copied().unwrap_or(0),
            2 => self.msg_hops.get(idx).copied().unwrap_or(0),
            3 => self.msg_rssi.get(idx).copied().unwrap_or(0),
            4 => self.msg_snr_x10.get(idx).copied().unwrap_or(0),
            5 => self.msg_timestamp_s.get(idx).copied().unwrap_or(0),
            6 => self.msg_mention.get(idx).copied().unwrap_or(0),
            _ => 0,
        }
    }
    fn msg_str_at(&self, packed: i32) -> &str {
        let field = (packed >> 16) & 0xFFFF;
        let idx = (packed & 0xFFFF) as usize;
        match field {
            0 => self.msg_sender.get(idx).map_or("", |s| s.as_str()),
            1 => self.msg_body.get(idx).map_or("", |s| s.as_str()),
            2 => self.msg_time_label.get(idx).map_or("", |s| s.as_str()),
            3 => self.msg_channel_tag.get(idx).map_or("", |s| s.as_str()),
            _ => "",
        }
    }
    fn pkt_count(&self) -> i32 { self.pkt_count }
    fn pkt_i32_at(&self, packed: i32) -> i32 {
        let field = (packed >> 16) & 0xFFFF;
        let idx = (packed & 0xFFFF) as usize;
        match field {
            0 => self.pkt_kind.get(idx).copied().unwrap_or(0),
            1 => self.pkt_rssi.get(idx).copied().unwrap_or(0),
            2 => self.pkt_snr_x10.get(idx).copied().unwrap_or(0),
            3 => self.pkt_hops.get(idx).copied().unwrap_or(0),
            4 => self.pkt_unix.get(idx).copied().unwrap_or(0),
            6 => self.pkt_payload_type.get(idx).copied().unwrap_or(0),
            7 => self.pkt_route.get(idx).copied().unwrap_or(0),
            _ => 0,
        }
    }
    fn pkt_str_at(&self, packed: i32) -> &str {
        let field = (packed >> 16) & 0xFFFF;
        let idx = (packed & 0xFFFF) as usize;
        match field {
            0 => self.pkt_name.get(idx).map_or("", |s| s.as_str()),
            1 => self.pkt_pubkey8.get(idx).map_or("", |s| s.as_str()),
            2 => self.pkt_detail.get(idx).map_or("", |s| s.as_str()),
            _ => "",
        }
    }
    fn chan_count(&self) -> i32 { self.chan_ids.len() as i32 }
    fn chan_i32_at(&self, packed: i32) -> i32 {
        let field = (packed >> 16) & 0xFFFF;
        let idx = (packed & 0xFFFF) as usize;
        match field {
            0 => self.chan_ids.get(idx).copied().unwrap_or(0),
            _ => 0,
        }
    }
    fn chan_str_at(&self, packed: i32) -> &str {
        let field = (packed >> 16) & 0xFFFF;
        let idx = (packed & 0xFFFF) as usize;
        match field {
            0 => self.chan_names.get(idx).map_or("", |s| s.as_str()),
            _ => "",
        }
    }
    fn on_msg_set_thread(&mut self, conv_id: i32) {
        self.msg_set_thread = Some(conv_id);
    }
    fn gps_alt_m(&self) -> i32 { self.gps_alt_m }
    fn gps_speed_x10(&self) -> i32 { self.gps_speed_x10 }
    fn gps_heading_deg(&self) -> i32 { self.gps_heading_deg }
    fn on_store_put(&mut self, key: &str, val: &str) {
        self.store_put = Some((String::from(key), String::from(val)));
    }
    fn on_store_del(&mut self, key: &str) {
        self.store_del = Some(String::from(key));
    }
    fn unix_secs(&self) -> i32 { self.unix_secs }
    fn sd_mounted(&self) -> bool { self.sd_mounted }
    fn battery_saver(&self) -> bool { self.battery_saver }
    fn on_log_open(&mut self, path: &str) {
        self.log_open = Some(String::from(path));
    }
    fn on_log_append(&mut self, line: &str) {
        self.log_append = Some(String::from(line));
    }
    fn on_log_close(&mut self) {
        self.log_close = true;
    }
    fn on_log_append_disc(&mut self, idx: i32) {
        self.log_append_disc = Some(idx);
    }
    fn on_disc_scan_now(&mut self) {
        self.disc_scan_now = true;
    }
    fn on_disc_set_filter(&mut self, repeaters_only: bool) {
        self.disc_set_filter = Some(repeaters_only);
    }
    fn on_send_advert_mode(&mut self, zero_hop: bool) {
        self.advert_mode_zero_hop = Some(zero_hop);
        self.requested_advert = true;
    }
    fn on_map_trail_clear(&mut self) {
        self.map_trail_clear = true;
    }
    fn on_map_trail_push(&mut self, lat_e6: i32, lon_e6: i32, accent: i32) {
        self.map_trail_push = Some((lat_e6, lon_e6, accent));
    }
    fn on_open_maps(&mut self) {
        self.open_maps = true;
    }
    fn on_network_upload(&mut self) {
        self.network_upload_request = true;
    }
    fn on_network_upload_confirm(&mut self) {
        self.network_upload_confirm = true;
    }
    fn on_network_upload_cancel(&mut self) {
        self.network_upload_cancel = true;
    }
    fn ward_upload_pending(&self) -> i32 {
        self.ward_upload_pending
    }
    fn textfield_value(&mut self) -> String {
        core::mem::take(&mut self.textfield_draft)
    }
    fn ward_probe_due(&self) -> bool {
        if !self.gps_has_fix || self.battery_saver || !self.sd_mounted {
            return false;
        }
        if self.ward_last_probe_uptime < 0 {
            return true;
        }
        let dt = self.uptime_secs.saturating_sub(self.ward_last_probe_uptime);
        if dt >= 20 {
            return true;
        }
        let dist = metis_mesh_core::mapp_vm::geo_distance_m(
            self.ward_last_lat_e6,
            self.ward_last_lon_e6,
            self.gps_lat_e6,
            self.gps_lon_e6,
        );
        dist >= 15
    }
    fn on_ward_mark_probe(&mut self) {
        self.ward_last_probe_uptime = self.uptime_secs;
        self.ward_last_lat_e6 = self.gps_lat_e6;
        self.ward_last_lon_e6 = self.gps_lon_e6;
    }
    fn fxfer_state(&self) -> i32 { self.fxfer_state }
    fn fxfer_pct(&self) -> i32 { self.fxfer_pct }
    fn fxfer_bytes(&self) -> i32 { self.fxfer_bytes }
    fn fxfer_peer_count(&self) -> i32 { self.fxfer_peer_count }
    fn fxfer_bt_on(&self) -> bool { self.fxfer_bt_on }
    fn fxfer_consent_pending(&self) -> bool { self.fxfer_consent_pending }
    fn fxfer_status(&self) -> &str { &self.fxfer_status }
    fn fxfer_peer_name(&self, idx: i32) -> &str {
        self.fxfer_peer_names
            .get(idx as usize)
            .map_or("", |s| s.as_str())
    }
    fn fxfer_file_name(&self) -> &str { &self.fxfer_file_name }
    fn fxfer_last_error(&self) -> &str { &self.fxfer_last_error }
    fn on_fxfer_enable_bt(&mut self) { self.fxfer_enable_bt = true; }
    fn on_fxfer_scan(&mut self) { self.fxfer_scan = true; }
    fn on_fxfer_recv_start(&mut self) { self.fxfer_recv_start = true; }
    fn on_fxfer_recv_stop(&mut self) { self.fxfer_recv_stop = true; }
    fn on_fxfer_cancel(&mut self) { self.fxfer_cancel = true; }
    fn on_fxfer_send_to(&mut self, idx: i32) { self.fxfer_send_to = Some(idx); }
    fn on_fxfer_set_path(&mut self, path: &str) {
        self.fxfer_set_path = Some(String::from(path));
    }
    fn rfd_i32_at(&self, packed: i32) -> i32 { self.rfd.i32_at(packed) }
    fn rfd_graph_path(&self) -> &str { &self.rfd.graph_path }
    fn on_rfd_selftest(&mut self) { self.rfd_selftest = true; }
    fn on_rfd_abort(&mut self) { self.rfd_abort = true; }
    fn on_rfd_apply(&mut self, fix: i32) { self.rfd_apply = Some(fix); }
}

const APPS_DATA_DIR: &str = "APPS_DATA";
const LOGS_DIR: &str = "LOGS";

fn market_action_needs_perm(action: &MarketAction, rt: &MarketRuntime, bit: u32) -> bool {
    match action {
        MarketAction::Launch(id) => rt
            .installed
            .iter()
            .find(|a| a.manifest.id == *id)
            .is_some_and(|a| a.manifest.permissions & bit != 0),
        MarketAction::AppEvent(_) | MarketAction::TextFieldSubmit { .. } => rt
            .running
            .as_ref()
            .is_some_and(|(b, _, _)| b.manifest.permissions & bit != 0),
        _ => false,
    }
}

/// True when the upcoming Market action will run bytecode that may read Discover / pkt log.
pub fn market_action_needs_disc(action: &MarketAction, rt: &MarketRuntime) -> bool {
    market_action_needs_perm(action, rt, perm::RADIO_RX)
}

/// True when the app may read contacts / #Public messages lists.
pub fn market_action_needs_contacts(action: &MarketAction, rt: &MarketRuntime) -> bool {
    market_action_needs_perm(action, rt, perm::CONTACTS)
}

/// True when the app may use the framework file-xfer pipe.
pub fn market_action_needs_fxfer(action: &MarketAction, rt: &MarketRuntime) -> bool {
    market_action_needs_perm(action, rt, perm::BLE_XFER)
}

/// Copy file-xfer engine snapshot into host syscall fields.
pub fn fill_fxfer_snapshot(host: &mut HostTelemetry, snap: &crate::fxfer::Snapshot) {
    host.fxfer_state = snap.state;
    host.fxfer_pct = snap.pct;
    host.fxfer_bytes = snap.bytes;
    host.fxfer_peer_count = snap.peer_count;
    host.fxfer_bt_on = snap.bt_on;
    host.fxfer_consent_pending = snap.consent_pending;
    host.fxfer_status = snap.status.clone();
    host.fxfer_file_name = snap.file_name.clone();
    host.fxfer_last_error = snap.last_error.clone();
    host.fxfer_peer_names = snap.peer_names.clone();
}

/// Copy `heard_contacts` into host syscall arrays (skip tombstones; cap 128).
#[inline(never)]
pub fn fill_contact_snapshot(
    host: &mut HostTelemetry,
    heard: &[(
        metis_mesh_core::records::StoredContact,
        metis_mesh_ui::ContactItem,
        Option<embassy_time::Instant>,
    )],
) {
    host.contact_role.clear();
    host.contact_favorite.clear();
    host.contact_saved.clear();
    host.contact_claimed.clear();
    host.contact_rssi.clear();
    host.contact_snr_x10.clear();
    host.contact_hops.clear();
    host.contact_last_seen.clear();
    host.contact_has_loc.clear();
    host.contact_lat_e6.clear();
    host.contact_lon_e6.clear();
    host.contact_name.clear();
    host.contact_pubkey8.clear();
    host.contact_role_label.clear();
    let mut n = 0i32;
    for (c, _, _) in heard.iter() {
        if c.deleted {
            continue;
        }
        if n >= 128 {
            break;
        }
        host.contact_role.push(i32::from(c.role));
        host.contact_favorite.push(i32::from(c.favorite));
        host.contact_saved.push(i32::from(c.saved));
        host.contact_claimed.push(i32::from(c.claimed));
        host.contact_rssi.push(i32::from(c.rssi_dbm));
        host.contact_snr_x10.push(i32::from(c.snr_x10));
        host.contact_hops.push(i32::from(c.hops));
        host.contact_last_seen.push(c.last_seen_ts as i32);
        let (has, lat, lon) = match c.location_e6 {
            Some((la, lo)) => (1, la, lo),
            None => (0, 0, 0),
        };
        host.contact_has_loc.push(has);
        host.contact_lat_e6.push(lat);
        host.contact_lon_e6.push(lon);
        host.contact_name.push(c.name.clone());
        let pk8: String = c
            .public_key
            .iter()
            .take(4)
            .map(|b| alloc::format!("{b:02X}"))
            .collect();
        host.contact_pubkey8.push(pk8);
        host.contact_role_label.push(String::from(match c.role {
            1 => "Repeater",
            2 => "Room",
            _ => "Companion",
        }));
        n += 1;
    }
    host.contacts_count = n;
}

/// Copy thread `MessageItem`s into host syscall arrays (body truncated to 96).
#[inline(never)]
pub fn fill_msg_snapshot(host: &mut HostTelemetry, messages: &[metis_mesh_ui::MessageItem]) {
    host.msg_outgoing.clear();
    host.msg_tx_ok.clear();
    host.msg_hops.clear();
    host.msg_rssi.clear();
    host.msg_snr_x10.clear();
    host.msg_timestamp_s.clear();
    host.msg_mention.clear();
    host.msg_sender.clear();
    host.msg_body.clear();
    host.msg_time_label.clear();
    host.msg_channel_tag.clear();
    for m in messages.iter().take(64) {
        host.msg_outgoing.push(i32::from(m.outgoing));
        let status = m.status.as_str();
        let tx_ok = if m.outgoing {
            i32::from(!status.eq_ignore_ascii_case("failed") && !status.eq_ignore_ascii_case("fail"))
        } else {
            1
        };
        host.msg_tx_ok.push(tx_ok);
        host.msg_hops.push(m.hops);
        host.msg_rssi.push(m.rssi);
        host.msg_snr_x10.push(parse_snr_label_x10(m.snr.as_str()));
        host.msg_timestamp_s.push(m.unix_secs);
        host.msg_mention.push(i32::from(m.has_self_mention));
        host.msg_sender.push(String::from(m.sender_raw.as_str()));
        let body = m.body.as_str();
        let mut end = body.len().min(96);
        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }
        host.msg_body.push(String::from(&body[..end]));
        host.msg_time_label.push(String::from(m.timestamp.as_str()));
        host.msg_channel_tag
            .push(String::from(m.channel_tag.as_str()));
    }
    host.messages_count = host.msg_outgoing.len() as i32;
}

/// Copy joined-channel ids/names into host syscall arrays (#Public excluded).
#[inline(never)]
pub fn fill_chan_snapshot(host: &mut HostTelemetry, channels: &[crate::ExtraChannel]) {
    host.chan_ids.clear();
    host.chan_names.clear();
    for ch in channels {
        host.chan_ids.push(ch.id);
        host.chan_names.push(ch.name.clone());
    }
}

fn parse_snr_label_x10(s: &str) -> i32 {
    // Expect forms like "+7.5 dB" / "-1.0 dB".
    let t = s.trim().trim_end_matches(" dB").trim_end_matches("dB").trim();
    if t.is_empty() {
        return 0;
    }
    let neg = t.starts_with('-');
    let t = t.trim_start_matches(['+', '-']);
    let mut parts = t.split('.');
    let whole: i32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let frac: i32 = parts
        .next()
        .and_then(|p| p.chars().next())
        .and_then(|c| c.to_digit(10))
        .map(|d| d as i32)
        .unwrap_or(0);
    let v = whole.saturating_mul(10).saturating_add(frac);
    if neg {
        -v
    } else {
        v
    }
}

/// Copy packet ring newest-first into host syscall arrays.
#[inline(never)]
pub fn fill_pkt_snapshot(host: &mut HostTelemetry, ring: &crate::pkt_log::PktLogRing) {
    host.pkt_kind.clear();
    host.pkt_rssi.clear();
    host.pkt_snr_x10.clear();
    host.pkt_hops.clear();
    host.pkt_unix.clear();
    host.pkt_payload_type.clear();
    host.pkt_route.clear();
    host.pkt_name.clear();
    host.pkt_pubkey8.clear();
    host.pkt_detail.clear();
    let n = ring.len();
    host.pkt_count = n as i32;
    for i in 0..n {
        let Some(e) = ring.get_newest(i) else {
            break;
        };
        host.pkt_kind.push(e.kind);
        host.pkt_rssi.push(e.rssi_dbm);
        host.pkt_snr_x10.push(e.snr_x10);
        host.pkt_hops.push(e.hops);
        host.pkt_unix.push(e.unix_secs);
        host.pkt_payload_type.push(i32::from(e.payload_type));
        host.pkt_route.push(i32::from(e.route));
        host.pkt_name.push(e.name.clone());
        host.pkt_pubkey8.push(e.pubkey8.clone());
        host.pkt_detail.push(e.detail.clone());
    }
}

/// Copy DiscoverView rows into host syscall arrays (same data as the UI model).
#[inline(never)]
pub fn fill_disc_snapshot(host: &mut HostTelemetry, ui: &metis_mesh_ui::MetisMeshWindow) {
    let model = ui.get_discovered_nodes();
    let n = slint::Model::row_count(&model);
    host.disc_count = n as i32;
    host.disc_rssi.clear();
    host.disc_snr_x10.clear();
    host.disc_remote_snr_x10.clear();
    host.disc_role.clear();
    host.disc_favorite.clear();
    host.disc_saved.clear();
    host.disc_name.clear();
    host.disc_route.clear();
    host.disc_pubkey8.clear();
    host.disc_role_label.clear();
    for i in 0..n {
        let Some(node) = slint::Model::row_data(&model, i) else {
            continue;
        };
        host.disc_rssi.push(node.rssi_dbm);
        host.disc_snr_x10.push(node.snr_x10);
        host.disc_remote_snr_x10.push(node.remote_snr_x10);
        host.disc_role.push(match node.role.as_str() {
            "Repeater" => 1,
            "Room" => 2,
            _ => 0,
        });
        host.disc_favorite.push(i32::from(node.favorite));
        host.disc_saved.push(i32::from(node.saved));
        host.disc_name.push(String::from(node.name.as_str()));
        host.disc_route.push(String::from(node.route.as_str()));
        host.disc_pubkey8
            .push(String::from(node.pubkey_short.as_str()));
        host.disc_role_label
            .push(String::from(node.role.as_str()));
    }
}

fn lend_app_session(rt: &mut MarketRuntime, host: &mut HostTelemetry) {
    host.store_kv = mem::take(&mut rt.app_store_kv);
    host.log_path = mem::take(&mut rt.app_log_path);
    host.log_lines = rt.app_log_lines;
    host.log_disc_seen = mem::take(&mut rt.app_log_disc_seen);
    host.last_error = rt.app_last_error;
    host.last_error_str = mem::take(&mut rt.app_last_error_str);
    host.ward_last_probe_uptime = rt.ward_last_probe_uptime;
    host.ward_last_lat_e6 = rt.ward_last_lat_e6;
    host.ward_last_lon_e6 = rt.ward_last_lon_e6;
    host.ward_upload_pending = rt.ward_upload_pending;
    host.textfield_draft = mem::take(&mut rt.app_textfield_draft);
}

fn reclaim_app_session(rt: &mut MarketRuntime, host: &mut HostTelemetry) {
    rt.app_store_kv = mem::take(&mut host.store_kv);
    rt.app_log_path = mem::take(&mut host.log_path);
    rt.app_log_lines = host.log_lines;
    rt.app_log_disc_seen = mem::take(&mut host.log_disc_seen);
    rt.app_last_error = host.last_error;
    rt.app_last_error_str = mem::take(&mut host.last_error_str);
    rt.ward_last_probe_uptime = host.ward_last_probe_uptime;
    rt.ward_last_lat_e6 = host.ward_last_lat_e6;
    rt.ward_last_lon_e6 = host.ward_last_lon_e6;
    rt.app_textfield_draft = mem::take(&mut host.textfield_draft);
    // Keep last CSV path/lines for consent upload after Stop closes the log.
    if !rt.app_log_path.is_empty() {
        rt.ward_last_log_path = rt.app_log_path.clone();
        rt.ward_last_log_lines = rt.app_log_lines;
    }
}

/// CSV row for Wardrive / Discover logging (matches docs schema).
fn format_disc_csv_row(host: &HostTelemetry, idx: usize) -> Option<String> {
    let name = host.disc_name.get(idx)?;
    let pubkey8 = host.disc_pubkey8.get(idx)?;
    let role = host.disc_role_label.get(idx).map_or("?", |s| s.as_str());
    let route = host.disc_route.get(idx).map_or("", |s| s.as_str());
    let rssi = host.disc_rssi.get(idx).copied().unwrap_or(0);
    let snr = host.disc_snr_x10.get(idx).copied().unwrap_or(0);
    let remote = host.disc_remote_snr_x10.get(idx).copied().unwrap_or(0);
    // Escape commas in names by replacing with space (CSV stays single-line).
    let safe_name: String = name.chars().map(|c| if c == ',' { ' ' } else { c }).collect();
    let safe_route: String = route.chars().map(|c| if c == ',' { ' ' } else { c }).collect();
    Some(format!(
        "{},{},{},{},{},{},{},{},{},{},{}",
        host.unix_secs,
        host.gps_lat_e6,
        host.gps_lon_e6,
        host.gps_alt_m,
        safe_name,
        pubkey8,
        role,
        rssi,
        snr,
        remote,
        safe_route
    ))
}

fn append_log_line(host: &mut HostTelemetry, sd: &mut SdService<'_, '_>, line: &str) {
    if host.log_path.is_empty() {
        host.last_error = 4;
        host.last_error_str = String::from("log not open");
        return;
    }
    if line.len() > 512 {
        host.last_error = 5;
        host.last_error_str = String::from("line too long");
        return;
    }
    if !sd.is_mounted() {
        host.last_error = 7;
        host.last_error_str = String::from("no SD");
        return;
    }
    let rel = host.log_path.strip_prefix("/sd/").unwrap_or(host.log_path.as_str());
    let mut buf = Vec::with_capacity(line.len() + 1);
    buf.extend_from_slice(line.as_bytes());
    buf.push(b'\n');
    match sd.append_file(rel, &buf) {
        Ok(()) => {
            host.log_lines = host.log_lines.saturating_add(1);
            host.last_error = 0;
            host.last_error_str.clear();
        }
        Err(_) => {
            host.last_error = 4;
            host.last_error_str = String::from("log io");
        }
    }
}

fn store_key_safe(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 32
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
}

fn store_file_path(app_id: &str, key: &str) -> String {
    format!("{APPS_DATA_DIR}/{app_id}/{key}")
}

fn encode_store_value(val: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(val.len() + 4);
    out.extend_from_slice(val.as_bytes());
    out.extend_from_slice(&metis_mesh_core::crc::crc32(val.as_bytes()).to_le_bytes());
    out
}

fn decode_store_value(raw: &[u8]) -> Option<String> {
    if raw.len() < 4 {
        return None;
    }
    let (body, crc_bytes) = raw.split_at(raw.len() - 4);
    let expect = u32::from_le_bytes([crc_bytes[0], crc_bytes[1], crc_bytes[2], crc_bytes[3]]);
    if metis_mesh_core::crc::crc32(body) != expect {
        return None;
    }
    core::str::from_utf8(body).ok().map(String::from)
}

/// Loads CRC-checked key files from `/flash/APPS_DATA/<app_id>/`.
pub fn load_app_store(fs: &mut FlashFs, app_id: &str) -> Vec<(String, String)> {
    let dir = format!("{APPS_DATA_DIR}/{app_id}");
    let Ok(entries) = fs.list(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut used = 0i32;
    for entry in entries {
        if entry.is_dir || !store_key_safe(&entry.name) {
            continue;
        }
        let path = format!("{dir}/{}", entry.name);
        let Ok(Some(raw)) = fs.read(&path) else {
            continue;
        };
        let Some(val) = decode_store_value(&raw) else {
            continue;
        };
        let add = (entry.name.len() + val.len()) as i32;
        if used + add > metis_mesh_core::mapp_vm::STORE_QUOTA_BYTES {
            break;
        }
        used += add;
        out.push((entry.name, val));
    }
    out
}

fn persist_store_put(
    fs: &mut FlashFs,
    sd: Option<&mut SdService<'_, '_>>,
    save_to_sd: bool,
    app_id: &str,
    key: &str,
    val: &str,
) -> Result<(), i32> {
    let path = store_file_path(app_id, key);
    let raw = encode_store_value(val);
    fs.write(&path, &raw).map_err(|_| 4)?;
    if save_to_sd {
        if let Some(sd) = sd {
            if sd.is_mounted() {
                let _ = sd.write_file(&path, &raw);
            }
        }
    }
    Ok(())
}

fn persist_store_del(
    fs: &mut FlashFs,
    sd: Option<&mut SdService<'_, '_>>,
    save_to_sd: bool,
    app_id: &str,
    key: &str,
) {
    let path = store_file_path(app_id, key);
    let _ = fs.remove(&path);
    if save_to_sd {
        if let Some(sd) = sd {
            if sd.is_mounted() {
                let _ = sd.remove_file(&path);
            }
        }
    }
}

fn resolve_log_abs(app_id: &str, rel: &str) -> Result<String, i32> {
    let rel = rel.trim_start_matches('/');
    if rel.is_empty() || rel.contains("..") || rel.len() > 96 {
        return Err(5);
    }
    if !rel
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.' || b == b'/')
    {
        return Err(5);
    }
    if let Some(rest) = rel.strip_prefix("LOGS/") {
        if rest.is_empty() {
            return Err(5);
        }
        Ok(format!("{LOGS_DIR}/{app_id}/{rest}"))
    } else {
        Ok(format!("{APPS_DATA_DIR}/{app_id}/{rel}"))
    }
}

fn apply_store_put_mem(host: &mut HostTelemetry, key: String, val: String) -> bool {
    if key.is_empty() || key.len() > 32 || val.len() > 256 || !store_key_safe(&key) {
        host.last_error = 5;
        host.last_error_str = String::from("bad store arg");
        return false;
    }
    let new_len = (key.len() + val.len()) as i32;
    let old_len = host
        .store_kv
        .iter()
        .find(|(k, _)| k == &key)
        .map_or(0, |(k, v)| (k.len() + v.len()) as i32);
    let used_now: i32 = host
        .store_kv
        .iter()
        .map(|(k, v)| (k.len() + v.len()) as i32)
        .sum();
    let used = used_now - old_len + new_len;
    if used > metis_mesh_core::mapp_vm::STORE_QUOTA_BYTES {
        host.last_error = 3;
        host.last_error_str = String::from("store quota");
        return false;
    }
    if let Some((_, slot)) = host.store_kv.iter_mut().find(|(k, _)| k == &key) {
        *slot = val;
    } else {
        host.store_kv.push((key, val));
    }
    true
}

/// Apply in-tick store/log intents (RAM + LittleFS / SD).
pub fn drain_v2_local_intents(
    host: &mut HostTelemetry,
    app_id: &str,
    fs: &mut FlashFs,
    mut sd: Option<&mut SdService<'_, '_>>,
    save_to_sd: bool,
) {
    if let Some((k, v)) = host.store_put.take() {
        if apply_store_put_mem(host, k.clone(), v.clone()) {
            match persist_store_put(fs, sd.as_deref_mut(), save_to_sd, app_id, &k, &v) {
                Ok(()) => {
                    host.last_error = 0;
                    host.last_error_str.clear();
                }
                Err(code) => {
                    host.last_error = code;
                    host.last_error_str = String::from("store io");
                }
            }
        }
    }
    if let Some(k) = host.store_del.take() {
        host.store_kv.retain(|(key, _)| key != &k);
        persist_store_del(fs, sd.as_deref_mut(), save_to_sd, app_id, &k);
        host.last_error = 0;
        host.last_error_str.clear();
    }
    if let Some(rel) = host.log_open.take() {
        match resolve_log_abs(app_id, &rel) {
            Ok(abs) => {
                let sd_ok = sd.as_ref().is_some_and(|s| s.is_mounted());
                if !sd_ok {
                    host.last_error = 7;
                    host.last_error_str = String::from("no SD");
                    host.log_path.clear();
                    host.log_disc_seen.clear();
                } else {
                    host.log_path = format!("/sd/{abs}");
                    host.log_lines = 0;
                    host.log_disc_seen.clear();
                    host.last_error = 0;
                    host.last_error_str.clear();
                }
            }
            Err(code) => {
                host.last_error = code;
                host.last_error_str = String::from("bad log path");
                host.log_path.clear();
                host.log_disc_seen.clear();
            }
        }
    }
    if let Some(line) = host.log_append.take() {
        let Some(sd) = sd.as_deref_mut() else {
            host.last_error = 7;
            host.last_error_str = String::from("no SD");
            return;
        };
        append_log_line(host, sd, &line);
    }
    if let Some(idx) = host.log_append_disc.take() {
        let Some(sd) = sd.as_deref_mut() else {
            host.last_error = 7;
            host.last_error_str = String::from("no SD");
            return;
        };
        let i = idx as usize;
        let Some(pk) = host.disc_pubkey8.get(i).cloned() else {
            host.last_error = 5;
            host.last_error_str = String::from("bad disc idx");
            return;
        };
        if host.log_disc_seen.iter().any(|s| s == &pk) {
            host.last_error = 0;
            host.last_error_str.clear();
        } else if let Some(line) = format_disc_csv_row(host, i) {
            append_log_line(host, sd, &line);
            if host.last_error == 0 {
                host.log_disc_seen.push(pk);
            }
        } else {
            host.last_error = 5;
            host.last_error_str = String::from("bad disc idx");
        }
    }
    if host.log_close {
        host.log_close = false;
        // Path/lines already mirrored to MarketRuntime via reclaim after this drain.
        host.log_path.clear();
        host.log_disc_seen.clear();
        host.last_error = 0;
        host.last_error_str.clear();
    }
}

/// Cap for one MeshMapper-compatible Wardrive HTTPS batch.
pub const WARD_UPLOAD_BATCH_MAX: usize = 50;

/// Build `{"data":[DISC…]}` JSON from a Wardrive CSV (header + rows).
///
/// Returns `(json, point_count)` or `None` when there are no data rows.
pub fn build_meshmapper_disc_json(
    csv: &str,
    device_contact: &str,
    radio_freq_mhz: f64,
) -> Option<(String, usize)> {
    let mut rows: Vec<&str> = csv.lines().filter(|l| !l.trim().is_empty()).collect();
    if rows.len() <= 1 {
        return None;
    }
    // Drop header.
    rows.remove(0);
    if rows.len() > WARD_UPLOAD_BATCH_MAX {
        let skip = rows.len() - WARD_UPLOAD_BATCH_MAX;
        rows = rows.split_off(skip);
    }

    let mut out = String::from("{\"data\":[");
    let mut n = 0usize;
    for line in rows.iter() {
        let cols: Vec<&str> = line.split(',').collect();
        if cols.len() < 9 {
            continue;
        }
        let unix: i64 = cols[0].parse().unwrap_or(0);
        let lat_e6: i32 = cols[1].parse().unwrap_or(0);
        let lon_e6: i32 = cols[2].parse().unwrap_or(0);
        let name = json_escape(cols[4]);
        let contact = json_escape(cols[5]);
        let rssi: i32 = cols[7].parse().unwrap_or(0);
        let snr_x10: i32 = cols[8].parse().unwrap_or(0);
        let lat = (lat_e6 as f64) / 1_000_000.0;
        let lon = (lon_e6 as f64) / 1_000_000.0;
        let snr = (snr_x10 as f64) / 10.0;
        let device = json_escape(device_contact);
        if n > 0 {
            out.push(',');
        }
        // MeshMapper Custom API / DedDrop-compatible DISC sighting.
        let _ = core::fmt::Write::write_fmt(
            &mut out,
            format_args!(
                "{{\"type\":\"DISC\",\"lat\":{lat:.6},\"lon\":{lon:.6},\"timestamp\":{unix},\"rssi\":{rssi},\"snr\":{snr:.1},\"name\":\"{name}\",\"contact\":\"{contact}\",\"uploader\":\"{device}\",\"radio_freq\":{radio_freq_mhz:.3}}}"
            ),
        );
        n += 1;
    }
    if n == 0 {
        return None;
    }
    out.push_str("]}");
    Some((out, n))
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' | '\r' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Pushes live GNSS satellites into `market-host-satellites` and returns a summary label.
#[inline(never)]
pub fn sync_skyplot_to_ui(
    ui: &metis_mesh_ui::MetisMeshWindow,
    sky: Option<&metis_mesh_core::gps::GpsSkyplot>,
) -> String {
    use slint::{ModelRc, SharedString, VecModel};
    let Some(sky) = sky else {
        ui.set_market_host_satellites(ModelRc::new(VecModel::<metis_mesh_ui::SatDot>::default()));
        return String::from("0 used • 0 view");
    };
    let sats = sky.satellites();
    let mut dots = Vec::with_capacity(sats.len());
    let mut used_count = 0usize;
    for sat in sats {
        if sat.prn == 0 {
            continue;
        }
        if sat.used_in_fix {
            used_count += 1;
        }
        let (x_px, y_px) =
            metis_mesh_core::gps::skyplot_xy(sat.elev_deg, sat.azim_deg, 48.0, 42.0);
        dots.push(metis_mesh_ui::SatDot {
            x_px,
            y_px,
            prn: SharedString::from(format!("{}", sat.prn).as_str()),
            used: sat.used_in_fix,
            snr: i32::from(sat.snr_db),
        });
    }
    let total = sats.iter().filter(|s| s.prn != 0).count();
    ui.set_market_host_satellites(ModelRc::new(VecModel::from(dots)));
    format!("{used_count} used • {total} view")
}

/// Builds a 264×44 SVG path (`-60..-120 dBm`) and `(peak, floor, busy_pct)` from 24 RSSI bins.
#[inline(never)]
pub fn build_spectrum_svg(samples: &[i16]) -> (String, i32, i32, i32) {
    use core::fmt::Write;
    let mut peak = -120i32;
    let mut floor = -60i32;
    let mut busy = 0i32;
    let mut path = String::with_capacity(512);
    let last = samples.len().saturating_sub(1).max(1) as i32;
    for (i, &s) in samples.iter().enumerate() {
        let dbm = i32::from(s).clamp(-120, -60);
        if dbm > peak {
            peak = dbm;
        }
        if dbm < floor {
            floor = dbm;
        }
        if dbm > -105 {
            busy += 1;
        }
        let x = (i as i32) * 264 / last;
        let y = 1 + ((-60 - dbm) * 40) / 60;
        if i == 0 {
            let _ = write!(&mut path, "M {} {}", x, y);
        } else {
            let _ = write!(&mut path, " L {} {}", x, y);
        }
    }
    let busy_pct = if samples.is_empty() {
        0
    } else {
        (busy * 100) / samples.len() as i32
    };
    (path, peak, floor, busy_pct)
}

/// Spectrum snapshot strings for `HostTelemetry`: scan status banner, peak
/// readout, and the three frequency axis labels. Out-of-line so the format
/// machinery stays out of the main task.
#[inline(never)]
pub fn spectrum_telemetry_strings(
    state: &metis_mesh_core::spectrum::SpectrumState,
    open: bool,
    scanning: bool,
) -> (String, String, String, String, String) {
    let (peak_dbm, peak_idx) = state.peak();
    let status = if !open {
        String::new()
    } else if scanning {
        String::from("Mesh paused while scanning")
    } else {
        String::from("Scan stopped — mesh live")
    };
    let peak = format!(
        "{} dBm @ {} MHz",
        peak_dbm,
        crate::radio::fmt_mhz(state.bin_freq_hz(peak_idx))
    );
    let axis_l = crate::radio::fmt_mhz(state.start_hz());
    let axis_c = crate::radio::fmt_mhz((state.start_hz() + state.stop_hz()) / 2);
    let axis_r = format!("{} MHz", crate::radio::fmt_mhz(state.stop_hz()));
    (status, peak, axis_l, axis_c, axis_r)
}

/// Renders the spectrum raster (trace plot over waterfall) into a Slint
/// image, 288x80: top 30 px plot the latest sweep (mint) and peak-hold
/// (amber) traces against the auto-scaled Y range with a channel marker;
/// the lower 50 px are the rolling waterfall, newest row at top, colored by
/// the floor-relative heat scale. Called at most once per second while the
/// Spectrum app is open.
pub fn render_spectrum_image(
    state: &metis_mesh_core::spectrum::SpectrumState,
    center_hz: u32,
) -> slint::Image {
    use metis_mesh_core::spectrum::{heat_rgb8, SPEC_BINS};
    use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

    const W: i32 = 288;
    const PLOT_H: i32 = 30;
    const WF_H: i32 = 50;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(W as u32, (PLOT_H + WF_H) as u32);
    let px = buf.make_mut_slice();
    let put = |px: &mut [Rgba8Pixel], x: i32, y: i32, c: [u8; 3]| {
        if x >= 0 && x < W && y >= 0 && y < PLOT_H + WF_H {
            px[(y * W + x) as usize] = Rgba8Pixel::new(c[0], c[1], c[2], 0xFF);
        }
    };

    // Background + horizontal gridlines at yhi / mid / ylo.
    for p in px.iter_mut() {
        *p = Rgba8Pixel::new(0x05, 0x07, 0x0D, 0xFF);
    }
    let (ylo, yhi) = (i32::from(state.ylo()), i32::from(state.yhi()));
    let span_db = (yhi - ylo).max(1);
    let y_of = |dbm: i32| -> i32 { (yhi - dbm) * (PLOT_H - 2) / span_db };
    for dbm in [yhi, (yhi + ylo) / 2, ylo] {
        let y = y_of(dbm);
        for x in 0..W {
            put(px, x, y, [0x1C, 0x27, 0x33]);
        }
    }

    let bins = state.bins();
    let hold = state.hold();
    let x_of_bin = |i: usize| -> i32 { (i as i32) * (W - 1) / (SPEC_BINS as i32 - 1) };
    // Area fill under the live trace, then peak-hold dots, then the trace.
    for i in 0..SPEC_BINS {
        let x = x_of_bin(i);
        let y = y_of(i32::from(bins[i]));
        for yy in y..PLOT_H {
            put(px, x, yy, [0x0A, 0x2A, 0x26]);
        }
    }
    for i in 0..SPEC_BINS {
        let x = x_of_bin(i);
        if hold[i] > bins[i] + 1 {
            put(px, x, y_of(i32::from(hold[i])), [0xB7, 0x79, 0x1F]);
        }
        put(px, x, y_of(i32::from(bins[i])), [0x34, 0xF5, 0xC5]);
        if i + 1 < SPEC_BINS {
            // Connect steep steps so fast risers don't look dotted.
            let (ya, yb) = (y_of(i32::from(bins[i])), y_of(i32::from(bins[i + 1])));
            let (lo, hi) = if ya <= yb { (ya, yb) } else { (yb, ya) };
            for yy in lo..=hi {
                put(px, x, yy, [0x34, 0xF5, 0xC5]);
            }
        }
    }

    // Waterfall: newest row at top, one data row per display row at most.
    let filled = state.waterfall_rows();
    let floor = state.floor_dbm();
    if filled > 0 {
        for dy in 0..WF_H {
            let age = (dy as usize * filled) / (WF_H as usize);
            let Some(row) = state.waterfall_row(age) else {
                continue;
            };
            for x in 0..W {
                let bin = (x as usize * SPEC_BINS) / (W as usize);
                put(px, x, PLOT_H + dy, heat_rgb8(row[bin], floor));
            }
        }
    }

    // Own-channel marker across both panels (drawn last so it stays visible).
    let cx = state.freq_to_x(center_hz, W);
    for y in 0..(PLOT_H + WF_H) {
        let cur = px[(y * W + cx) as usize];
        let blend = |c: u8| -> u8 { ((u16::from(c) * 6 + 230 * 4) / 10) as u8 };
        px[(y * W + cx) as usize] =
            Rgba8Pixel::new(blend(cur.r), blend(cur.g), blend(cur.b), 0xFF);
    }

    Image::from_rgba8(buf)
}

fn inject_fxfer_consent_widgets(
    host: &HostTelemetry,
    widgets: &mut alloc::vec::Vec<metis_mesh_core::mapp_vm::HostWidget>,
) {
    if !host.fxfer_consent_pending {
        return;
    }
    let msg = if host.fxfer_status.is_empty() {
        alloc::format!("Accept file {}?", host.fxfer_file_name)
    } else {
        host.fxfer_status.clone()
    };
    widgets.insert(
        0,
        metis_mesh_core::mapp_vm::HostWidget::Banner {
            action_id: 9001,
            message: msg,
            button: String::from("Accept"),
            accent: true,
        },
    );
    widgets.insert(
        1,
        metis_mesh_core::mapp_vm::HostWidget::ButtonRow {
            buttons: alloc::vec![(9002, String::from("Decline"), false)],
        },
    );
}

fn run_app_event_tick(
    rt: &mut MarketRuntime,
    host: &mut HostTelemetry,
    ui: &metis_mesh_ui::MetisMeshWindow,
    fs: &mut FlashFs,
    sd: &mut Option<&mut SdService<'_, '_>>,
    act_id: i32,
) {
    use slint::SharedString;
    lend_app_session(rt, host);
    let app_id = rt
        .running
        .as_ref()
        .map(|(b, _, _)| b.manifest.id.clone())
        .unwrap_or_default();
    let tick = {
        let (bundle, vm_state, _) = rt.running.as_mut().unwrap();
        metis_mesh_core::mapp_vm::run_tick(&bundle.payload, vm_state, act_id, host)
    };
    match tick {
        Ok(mut widgets) => {
            inject_fxfer_consent_widgets(host, &mut widgets);
            let save_to_sd = ui.get_save_to_sd();
            drain_v2_local_intents(host, &app_id, fs, sd.as_deref_mut(), save_to_sd);
            reclaim_app_session(rt, host);
            ui.set_market_host_widgets(
                metis_mesh_ui::mapp_bridge::widgets_to_model_with_waterfall(
                    ui,
                    &widgets,
                    host.spec_waterfall_img.clone(),
                ),
            );
            ui.set_market_host_list_rows(metis_mesh_ui::mapp_bridge::list_rows_to_model(&widgets));
            ui.set_market_status_banner(SharedString::new());
            ui.set_market_status_is_error(false);
        }
        Err(err) => {
            reclaim_app_session(rt, host);
            ui.set_market_status_banner(SharedString::from(format!("VM trap: {err:?}").as_str()));
            ui.set_market_status_is_error(true);
        }
    }
}

/// Handles a queued Metis Market / `.mapp` runtime action. Kept `#[inline(never)]` so its
/// literals stay in their own section outside `embassy_main_task`.
/// Returns `(needs_flash_usage_refresh, requested_advert)`.
#[inline(never)]
pub fn handle_action(
    rt: &mut MarketRuntime,
    action: MarketAction,
    ui: &metis_mesh_ui::MetisMeshWindow,
    fs: &mut FlashFs,
    kv: &mut crate::storage::InternalFlash,
    emoji_registry: &core::cell::RefCell<crate::display::EmojiRegistry>,
    mut sd: Option<&mut SdService<'_, '_>>,
    host: &mut HostTelemetry,
) -> (bool, bool) {
    use slint::{ModelRc, SharedString, VecModel};

    let mut needs_rescan = false;
    match action {
        MarketAction::SetCategory(cat) => {
            rt.category = cat;
            let sd_mounted = sd.as_ref().is_some_and(|s| s.is_mounted());
            rt.sync_models(ui, sd_mounted);
        }
        MarketAction::RescanLocal => {
            needs_rescan = true;
        }
        MarketAction::StartUpdates => {
            if !rt.start_updates(ui) {
                ui.set_market_updating(false);
                ui.set_market_updates_available(rt.update_queue.len() as i32);
            }
        }
        MarketAction::CancelUpdates => {
            rt.cancel_updates(ui);
            ui.set_market_status_banner(SharedString::from(
                "Updates cancelled. Items already updated are kept.",
            ));
            ui.set_market_status_is_error(false);
        }
        MarketAction::Refresh => {
            needs_rescan = true;
            if ui.get_wifi_on() && ui.get_wifi_status().as_str().starts_with("Connected:") {
                ui.set_market_syncing(true);
                ui.set_market_status_banner(SharedString::from("Syncing Market catalog…"));
                ui.set_market_status_is_error(false);
                crate::wireless::send_cmd(crate::wireless::WirelessCmd::MarketSync);
            } else {
                ui.set_market_status_banner(SharedString::from(
                    "Local storage refreshed (connect Wi-Fi to sync the Market)",
                ));
                ui.set_market_status_is_error(false);
            }
        }
        MarketAction::Launch(app_id) => {
            if let Some(app) = rt.installed.iter().find(|a| a.manifest.id == app_id).cloned() {
                match load_bundle(&app, fs, sd.as_deref_mut()) {
                    Ok(bundle) => {
                        if let Some(why) = mapp::os_api_block_reason(bundle.manifest.min_os_api, "") {
                            let msg = format!("{}: {why}", bundle.manifest.name);
                            ui.set_market_status_banner(SharedString::from(msg.as_str()));
                            ui.set_market_status_is_error(true);
                        } else {
                            if rt.app_store_id != bundle.manifest.id {
                                rt.app_store_id = bundle.manifest.id.clone();
                                rt.app_store_kv = load_app_store(fs, &rt.app_store_id);
                                rt.app_log_path.clear();
                                rt.app_log_lines = 0;
                                rt.app_log_disc_seen.clear();
                                rt.ward_last_probe_uptime = -1;
                                rt.ward_last_lat_e6 = 0;
                                rt.ward_last_lon_e6 = 0;
                                rt.app_last_error = 0;
                                rt.app_last_error_str.clear();
                                rt.msg_thread = 0;
                            }
                            lend_app_session(rt, host);
                            let mut vm_state =
                                metis_mesh_core::mapp_vm::VmState::new(bundle.manifest.permissions);
                            match metis_mesh_core::mapp_vm::run_tick(&bundle.payload, &mut vm_state, 0, host) {
                                Ok(mut widgets) => {
                                    inject_fxfer_consent_widgets(host, &mut widgets);
                                    let save_to_sd = ui.get_save_to_sd();
                                    drain_v2_local_intents(
                                        host,
                                        &bundle.manifest.id,
                                        fs,
                                        sd.as_deref_mut(),
                                        save_to_sd,
                                    );
                                    reclaim_app_session(rt, host);
                                    ui.set_market_active_app_id(SharedString::from(bundle.manifest.id.as_str()));
                                    ui.set_market_active_app_name(SharedString::from(bundle.manifest.name.as_str()));
                                    ui.set_market_active_app_version(SharedString::from(bundle.manifest.version.as_str()));
                                    ui.set_market_active_app_storage(SharedString::from(app.location.label()));
                                    ui.set_market_host_widgets(metis_mesh_ui::mapp_bridge::widgets_to_model_with_waterfall(ui, &widgets, host.spec_waterfall_img.clone()));
                                    ui.set_market_host_list_rows(metis_mesh_ui::mapp_bridge::list_rows_to_model(&widgets));
                                    ui.set_market_status_banner(SharedString::new());
                                    ui.set_market_status_is_error(false);
                                    rt.running = Some((bundle, vm_state, app.location));
                                }
                                Err(err) => {
                                    reclaim_app_session(rt, host);
                                    ui.set_market_status_banner(SharedString::from(format!("App error: {err:?}").as_str()));
                                    ui.set_market_status_is_error(true);
                                }
                            }
                        }
                    }
                    Err(msg) => {
                        ui.set_market_status_banner(SharedString::from(msg.as_str()));
                        ui.set_market_status_is_error(true);
                    }
                }
            }
        }
        MarketAction::Close => {
            rt.running = None;
            rt.msg_thread = 0;
            ui.set_market_active_app_id(SharedString::new());
            ui.set_market_host_widgets(ModelRc::new(VecModel::<metis_mesh_ui::HostWidgetItem>::default()));
            ui.set_market_host_list_rows(ModelRc::new(VecModel::<metis_mesh_ui::MarketListRow>::default()));
            ui.set_market_status_banner(SharedString::new());
            ui.set_market_status_is_error(false);
        }
        MarketAction::TextFieldSubmit { action_id, text } => {
            // Cap Q10/Terminal-style single line (~64 chars).
            let mut draft = text;
            if draft.len() > 64 {
                draft.truncate(64);
            }
            rt.app_textfield_draft = draft;
            if rt.running.is_some() {
                run_app_event_tick(rt, host, ui, fs, &mut sd, action_id);
            }
        }
        MarketAction::AppEvent(act_id) => {
            if rt.running.is_some() {
                run_app_event_tick(rt, host, ui, fs, &mut sd, act_id);
            }
        }
        MarketAction::InstallSideload(filename) => {
            let save_to_sd = ui.get_save_to_sd();
            match install_sideload(&filename, save_to_sd, fs, sd.as_deref_mut()) {
                Ok(msg) => {
                    ui.set_market_status_banner(SharedString::from(msg.as_str()));
                    ui.set_market_status_is_error(false);
                    needs_rescan = true;
                }
                Err(msg) => {
                    ui.set_market_status_banner(SharedString::from(msg.as_str()));
                    ui.set_market_status_is_error(true);
                }
            }
        }
        MarketAction::InstallOnline(app_id) => {
            if rt.update_already_scheduled(&app_id) {
                // The auto-update queue already owns this download.
            } else if let Some(cat) = rt.catalog.as_ref() {
                if let Some(entry) = cat.apps.iter().find(|e| e.id == app_id) {
                    if let Some(why) = entry.block_reason() {
                        let msg = format!("{}: {why}", entry.name);
                        ui.set_market_status_banner(SharedString::from(msg.as_str()));
                        ui.set_market_status_is_error(true);
                    } else {
                        dispatch_market_download(&entry.file, &entry.name, ui, "Downloading");
                    }
                } else if let Some(entry) = cat.packs.iter().find(|e| e.id == app_id) {
                    dispatch_market_download(&entry.file, &entry.name, ui, "Downloading");
                }
            }
        }
        MarketAction::Remove(app_id) => {
            if app_id == "emoji.twemoji"
                || rt
                    .installed_packs
                    .iter()
                    .any(|p| p.kind == packs::PackKind::Emoji && app_id == "emoji.twemoji")
            {
                match packs::remove_emoji_pack(fs, kv, sd.as_deref_mut()) {
                    Ok(msg) => {
                        emoji_registry.borrow_mut().clear_pack();
                        ui.set_emoji_pack_loaded(false);
                        ui.set_emoji_picker_cat(-1);
                        let entries = emoji_registry.borrow().picker_entries(-1);
                        ui.set_emoji_picker_items(ModelRc::new(VecModel::from(entries)));
                        ui.set_market_status_banner(SharedString::from(msg.as_str()));
                        ui.set_market_status_is_error(false);
                        needs_rescan = true;
                    }
                    Err(msg) => {
                        ui.set_market_status_banner(SharedString::from(msg.as_str()));
                        ui.set_market_status_is_error(true);
                    }
                }
            } else if let Some(app) = rt.installed.iter().find(|a| a.manifest.id == app_id).cloned()
            {
                match remove_installed(&app, fs, sd.as_deref_mut()) {
                    Ok(msg) => {
                        ui.set_market_status_banner(SharedString::from(msg.as_str()));
                        ui.set_market_status_is_error(false);
                        needs_rescan = true;
                    }
                    Err(msg) => {
                        ui.set_market_status_banner(SharedString::from(msg.as_str()));
                        ui.set_market_status_is_error(true);
                    }
                }
            }
        }
        MarketAction::Move(app_id) => {
            if let Some(app) = rt.installed.iter().find(|a| a.manifest.id == app_id).cloned() {
                match move_installed(&app, fs, sd.as_deref_mut()) {
                    Ok(msg) => {
                        ui.set_market_status_banner(SharedString::from(msg.as_str()));
                        ui.set_market_status_is_error(false);
                        needs_rescan = true;
                    }
                    Err(msg) => {
                        ui.set_market_status_banner(SharedString::from(msg.as_str()));
                        ui.set_market_status_is_error(true);
                    }
                }
            }
        }
    }

    if needs_rescan {
        MARKET_LOCAL_DIRTY.store(false, core::sync::atomic::Ordering::Relaxed);
        let sd_mounted = sd.as_ref().is_some_and(|s| s.is_mounted());
        rt.installed = scan_installed(fs, sd.as_deref_mut());
        rt.sideloads = scan_sd_sideloads(sd);
        rt.installed_packs = packs::scan_installed_packs_with_emoji(fs, kv);
        rt.sync_models(ui, sd_mounted);
    }

    (needs_rescan, host.requested_advert)
}

fn is_mapp_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".map") || lower.ends_with(".mapp")
}

/// Seed built-in launcher shortcuts and wire the pin-toggle callback.
pub(crate) fn populate_app_shortcuts(
    ui: &metis_mesh_ui::MetisMeshWindow,
    pinned_ids: &[String],
) -> alloc::rc::Rc<core::cell::RefCell<Vec<metis_mesh_ui::AppShortcut>>> {
    use alloc::rc::Rc;
    use core::cell::RefCell;
    use slint::{Color, ComponentHandle, ModelRc, VecModel};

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
        metis_mesh_ui::AppShortcut {
            id: "chat".into(),
            label: "Chat".into(),
            glyph: "✉".into(),
            accent: rgb(0x34D399),
            badge: 0,
            pinned: is_pinned("chat"),
        },
        metis_mesh_ui::AppShortcut {
            id: "contacts".into(),
            label: "Contacts".into(),
            glyph: "☺".into(),
            accent: rgb(0xA78BFA),
            badge: 0,
            pinned: is_pinned("contacts"),
        },
        metis_mesh_ui::AppShortcut {
            id: "map".into(),
            label: "Map".into(),
            glyph: "◎".into(),
            accent: rgb(0xFBBF24),
            badge: 0,
            pinned: is_pinned("map"),
        },
        metis_mesh_ui::AppShortcut {
            id: "mentions".into(),
            label: "Mentions".into(),
            glyph: "@".into(),
            accent: rgb(0xF59E0B),
            badge: 0,
            pinned: is_pinned("mentions"),
        },
        metis_mesh_ui::AppShortcut {
            id: "admin".into(),
            label: "Admin".into(),
            glyph: "#".into(),
            accent: rgb(0xFACC15),
            badge: 0,
            pinned: is_pinned("admin"),
        },
        metis_mesh_ui::AppShortcut {
            id: "files".into(),
            label: "SD Files".into(),
            glyph: "▤".into(),
            accent: rgb(0xFBBF24),
            badge: 0,
            pinned: is_pinned("files"),
        },
        metis_mesh_ui::AppShortcut {
            id: "market".into(),
            label: "Market".into(),
            glyph: "⊞".into(),
            accent: rgb(0x38BDF8),
            badge: 0,
            pinned: is_pinned("market"),
        },
        metis_mesh_ui::AppShortcut {
            id: "settings".into(),
            label: "Settings".into(),
            glyph: "⚙".into(),
            accent: rgb(0x94A3B8),
            badge: 0,
            pinned: is_pinned("settings"),
        },
    ]));

    let sync = |ui: &metis_mesh_ui::MetisMeshWindow, apps: &[metis_mesh_ui::AppShortcut]| {
        let pinned: Vec<metis_mesh_ui::AppShortcut> = apps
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
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let mut apps = all_cb.borrow_mut();
        let current_pinned = apps.iter().filter(|a| a.pinned).count();
        if let Some(app) = apps.iter_mut().find(|a| a.id == id) {
            if app.pinned {
                app.pinned = false;
            } else if current_pinned < MAX_PINNED_APPS {
                app.pinned = true;
            }
        }
        let pinned: Vec<metis_mesh_ui::AppShortcut> = apps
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
