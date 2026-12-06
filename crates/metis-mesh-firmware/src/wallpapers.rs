//! Desktop wallpaper discovery and Slint image load (`/flash/WPAPER` then `/sd/wpaper`).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use esp_println::println;
use metis_mesh_core::wallpaper::{self, WALLPAPER_H, WALLPAPER_W};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer, SharedString};

use crate::flash_fs::FlashFs;
use crate::packs::{WPAPER_FLASH_DIR, WPAPER_SD_DIR};
use crate::sd::SdService;

/// One discovered wallpaper: FAT 8.3 filename + pretty UI label.
#[derive(Clone, Debug)]
pub struct WallpaperEntry {
    pub filename: String,
    pub label: String,
    /// True when the flash copy exists (path hint prefers `/flash/WPAPER/`).
    pub on_flash: bool,
}

/// Flash-first, then SD; dedupe by uppercase filename (flash wins).
pub fn list_wallpapers(
    fs: &mut FlashFs,
    sd: Option<&mut SdService<'_, '_>>,
) -> Vec<WallpaperEntry> {
    let mut out: Vec<WallpaperEntry> = Vec::new();

    if let Ok(entries) = fs.list(WPAPER_FLASH_DIR) {
        for e in entries {
            if e.is_dir || !has_png(&e.name) {
                continue;
            }
            let filename = e.name.to_ascii_uppercase();
            if out.iter().any(|x| x.filename == filename) {
                continue;
            }
            let path = format!("{WPAPER_FLASH_DIR}/{}", e.name);
            let Ok(Some(raw)) = fs.read(&path) else {
                continue;
            };
            if wallpaper::validate_wallpaper_png(&raw).is_err() {
                continue;
            }
            let label = wallpaper::pretty_label(&filename);
            out.push(WallpaperEntry {
                filename,
                label,
                on_flash: true,
            });
        }
    }

    if let Some(sd) = sd {
        if sd.is_mounted() {
            if let Ok(files) = sd.list_dir(WPAPER_SD_DIR) {
                for f in files {
                    if f.size == 0 || !has_png(&f.name) {
                        continue;
                    }
                    let filename = f.name.to_ascii_uppercase();
                    if out.iter().any(|x| x.filename == filename) {
                        continue;
                    }
                    let sd_path = format!("{WPAPER_SD_DIR}/{}", f.name);
                    let Ok(Some(raw)) = sd.read_file(&sd_path) else {
                        continue;
                    };
                    if wallpaper::validate_wallpaper_png(&raw).is_err() {
                        continue;
                    }
                    let label = wallpaper::pretty_label(&filename);
                    out.push(WallpaperEntry {
                        filename,
                        label,
                        on_flash: false,
                    });
                }
            }
        }
    }

    out.sort_by(|a, b| {
        a.label
            .to_ascii_lowercase()
            .cmp(&b.label.to_ascii_lowercase())
    });
    out
}

/// Resolves where a selected wallpaper lives for the Settings path hint.
pub fn resolve_path_hint(
    filename: &str,
    fs: &mut FlashFs,
    sd: Option<&mut SdService<'_, '_>>,
) -> String {
    let file = wallpaper::migrate_legacy_name(filename);
    if file.is_empty() {
        return String::from("/flash/WPAPER/");
    }
    let flash_path = format!("{WPAPER_FLASH_DIR}/{file}");
    if matches!(fs.read(&flash_path), Ok(Some(_))) {
        return format!("/flash/WPAPER/{file}");
    }
    if let Some(sd) = sd {
        if sd.is_mounted() {
            let sd_path = format!("{WPAPER_SD_DIR}/{file}");
            if matches!(sd.read_file(&sd_path), Ok(Some(_))) {
                return format!("/sd/wpaper/{file}");
            }
        }
    }
    format!("/flash/WPAPER/{file}")
}

/// Loads `bg_image_name` (filename or legacy pretty) into a Slint RGBA image.
pub fn load_wallpaper_image(
    stored_name: &str,
    fs: &mut FlashFs,
    sd: Option<&mut SdService<'_, '_>>,
) -> Option<Image> {
    let file = wallpaper::migrate_legacy_name(stored_name);
    if file.is_empty() {
        return None;
    }
    let raw = read_wallpaper_bytes(&file, fs, sd)?;
    let img = match wallpaper::decode_wallpaper_rgb565(&raw) {
        Ok(i) => i,
        Err(e) => {
            println!("wallpapers: decode {file} failed ({e})");
            return None;
        }
    };
    Some(rgb565_to_slint(&img.rgb565))
}

fn read_wallpaper_bytes(
    file: &str,
    fs: &mut FlashFs,
    sd: Option<&mut SdService<'_, '_>>,
) -> Option<Vec<u8>> {
    let flash_path = format!("{WPAPER_FLASH_DIR}/{file}");
    if let Ok(Some(raw)) = fs.read(&flash_path) {
        return Some(raw);
    }
    // Case-insensitive flash scan (LittleFS may preserve authoring case).
    if let Ok(entries) = fs.list(WPAPER_FLASH_DIR) {
        for e in entries {
            if e.is_dir {
                continue;
            }
            if e.name.eq_ignore_ascii_case(file) {
                let path = format!("{WPAPER_FLASH_DIR}/{}", e.name);
                if let Ok(Some(raw)) = fs.read(&path) {
                    return Some(raw);
                }
            }
        }
    }
    if let Some(sd) = sd {
        if sd.is_mounted() {
            let sd_path = format!("{WPAPER_SD_DIR}/{file}");
            if let Ok(Some(raw)) = sd.read_file(&sd_path) {
                return Some(raw);
            }
            if let Ok(files) = sd.list_dir(WPAPER_SD_DIR) {
                for f in files {
                    if f.name.eq_ignore_ascii_case(file) {
                        let path = format!("{WPAPER_SD_DIR}/{}", f.name);
                        if let Ok(Some(raw)) = sd.read_file(&path) {
                            return Some(raw);
                        }
                    }
                }
            }
        }
    }
    None
}

fn rgb565_to_slint(rgb565: &[u16]) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(WALLPAPER_W, WALLPAPER_H);
    let pixels = buf.make_mut_slice();
    let n = (WALLPAPER_W as usize) * (WALLPAPER_H as usize);
    for i in 0..n {
        let px = rgb565.get(i).copied().unwrap_or(0);
        let r = (((px >> 11) & 0x1F) as u8) << 3;
        let g = (((px >> 5) & 0x3F) as u8) << 2;
        let b = ((px & 0x1F) as u8) << 3;
        pixels[i] = Rgba8Pixel {
            r,
            g,
            b,
            a: 255,
        };
    }
    Image::from_rgba8(buf)
}

/// Publishes wallpaper list models + path hint onto the UI.
pub fn publish_wallpaper_models(
    ui: &metis_mesh_ui::MetisMeshWindow,
    fs: &mut FlashFs,
    mut sd: Option<&mut SdService<'_, '_>>,
) {
    use metis_mesh_ui::Theme;
    use slint::{ComponentHandle, ModelRc, VecModel};

    let theme = ui.global::<Theme>();
    let entries = list_wallpapers(fs, sd.as_deref_mut());
    let labels: Vec<SharedString> = entries
        .iter()
        .map(|e| SharedString::from(e.label.as_str()))
        .collect();
    let files: Vec<SharedString> = entries
        .iter()
        .map(|e| SharedString::from(e.filename.as_str()))
        .collect();
    ui.set_installed_wallpaper_labels(ModelRc::new(VecModel::from(labels)));
    ui.set_installed_wallpaper_files(ModelRc::new(VecModel::from(files)));

    let selected = wallpaper::migrate_legacy_name(theme.get_bg_image_name().as_str());
    if selected.as_str() != theme.get_bg_image_name().as_str() {
        theme.set_bg_image_name(SharedString::from(selected.as_str()));
    }
    // Prefer flash/SD presence from the just-built list (avoids a second SD borrow).
    let hint = if let Some(e) = entries.iter().find(|e| e.filename == selected) {
        if e.on_flash {
            format!("/flash/WPAPER/{selected}")
        } else {
            format!("/sd/wpaper/{selected}")
        }
    } else if selected.is_empty() {
        String::from("/flash/WPAPER/")
    } else {
        resolve_path_hint(&selected, fs, sd.as_deref_mut())
    };
    ui.set_wallpaper_path_hint(SharedString::from(hint.as_str()));
    ui.set_wallpaper_selected_label(SharedString::from(
        wallpaper::pretty_label(&selected).as_str(),
    ));
}

/// Reloads the desktop wallpaper image when Image mode is active.
pub fn refresh_wallpaper_image(
    ui: &metis_mesh_ui::MetisMeshWindow,
    fs: &mut FlashFs,
    mut sd: Option<&mut SdService<'_, '_>>,
) {
    use metis_mesh_ui::Theme;
    use slint::ComponentHandle;

    let theme = ui.global::<Theme>();
    if theme.get_bg_mode().as_str() != "Image" {
        ui.set_wallpaper_image_ready(false);
        return;
    }
    let name = wallpaper::migrate_legacy_name(theme.get_bg_image_name().as_str());
    match load_wallpaper_image(&name, fs, sd.as_deref_mut()) {
        Some(img) => {
            ui.set_wallpaper_image(img);
            ui.set_wallpaper_image_ready(true);
        }
        None => {
            ui.set_wallpaper_image_ready(false);
        }
    }
}

fn has_png(name: &str) -> bool {
    name.len() >= 4 && name[name.len() - 4..].eq_ignore_ascii_case(".png")
}
