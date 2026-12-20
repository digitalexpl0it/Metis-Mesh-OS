//! Desktop wallpaper discovery and Slint image load (`/flash/WPAPER` then `/sd/wpaper`).
//!
//! Picker thumbnails are cached in `/flash/WPTHUMB` so each PNG is decoded once, not on
//! every boot: a full 320×240 decode blocks the render loop for hundreds of milliseconds.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use esp_println::println;
use metis_mesh_core::crc::crc32;
use metis_mesh_core::wallpaper::{self, WALLPAPER_H, WALLPAPER_W};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use crate::flash_fs::FlashFs;
use crate::packs::{WPAPER_FLASH_DIR, WPAPER_SD_DIR};
use crate::sd::SdService;

/// One discovered wallpaper: FAT 8.3 filename + pretty UI label.
#[derive(Clone, Debug)]
pub struct WallpaperEntry {
    pub filename: String,
    pub label: String,
    /// True when the flash copy exists (SD copies disappear with the card).
    #[allow(dead_code)]
    pub on_flash: bool,
    /// Source PNG size in bytes; keys the thumbnail cache.
    pub size: u32,
}

/// Flash-first, then SD; dedupe by uppercase filename (flash wins). Only PNG headers are
/// read here; a file that later fails to decode just has no thumbnail and won't apply.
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
            let Ok(Some(head)) = fs.read_prefix(&path, wallpaper::WALLPAPER_HEADER_BYTES) else {
                continue;
            };
            if wallpaper::check_wallpaper_header(&head, e.size as usize).is_err() {
                continue;
            }
            let label = wallpaper::pretty_label(&filename);
            out.push(WallpaperEntry {
                filename,
                label,
                on_flash: true,
                size: e.size,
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
                    let mut head = [0u8; wallpaper::WALLPAPER_HEADER_BYTES];
                    let Ok(n) = sd.read_at(&sd_path, 0, &mut head) else {
                        continue;
                    };
                    if wallpaper::check_wallpaper_header(&head[..n], f.size as usize).is_err() {
                        continue;
                    }
                    let label = wallpaper::pretty_label(&filename);
                    out.push(WallpaperEntry {
                        filename,
                        label,
                        on_flash: false,
                        size: f.size as u32,
                    });
                }
            }
        }
    }

    metis_mesh_core::small_sort::insertion_sort_by(&mut out, |a, b| {
        a.label
            .to_ascii_lowercase()
            .cmp(&b.label.to_ascii_lowercase())
    });
    out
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

/// Thumbnail cache directory on `/flash` (one file per wallpaper, same filename).
const THUMB_DIR: &str = "WPTHUMB";
const THUMB_MAGIC: &[u8; 4] = b"MWT2";
/// magic, width u16, height u16, source size u32, CRC-32 of the RGBA payload u32.
const THUMB_HEADER: usize = 16;

fn thumb_path(file: &str) -> String {
    format!("{THUMB_DIR}/{file}")
}

/// Returns the filmstrip thumbnail for one wallpaper: from the flash cache when it matches
/// `src_size`, otherwise by decoding the PNG (the full-size RGB565 buffer is freed before
/// returning) and caching the result. Cache write failures only cost a re-decode next boot.
pub fn load_wallpaper_thumb(
    file: &str,
    src_size: u32,
    fs: &mut FlashFs,
    sd: Option<&mut SdService<'_, '_>>,
) -> Option<metis_mesh_ui::theme_catalog::Pixels> {
    if let Some(px) = read_cached_thumb(file, src_size, fs) {
        return Some(px);
    }
    let raw = read_wallpaper_bytes(file, fs, sd)?;
    let thumb = match wallpaper::decode_wallpaper_rgb565(&raw) {
        Ok(img) => metis_mesh_ui::theme_catalog::thumb_from_rgb565(&img.rgb565, WALLPAPER_W, WALLPAPER_H),
        Err(e) => {
            println!("wallpapers: thumb {file} failed ({e})");
            None
        }
    }?;
    let size = u32::try_from(raw.len()).unwrap_or(u32::MAX);
    drop(raw);
    write_cached_thumb(file, size, &thumb, fs);
    Some(thumb)
}

fn read_cached_thumb(
    file: &str,
    src_size: u32,
    fs: &mut FlashFs,
) -> Option<metis_mesh_ui::theme_catalog::Pixels> {
    let raw = fs.read(&thumb_path(file)).ok()??;
    let (hdr, body) = raw.split_at_checked(THUMB_HEADER)?;
    let u16_at = |i: usize| u32::from(u16::from_le_bytes([hdr[i], hdr[i + 1]]));
    let u32_at = |i: usize| u32::from_le_bytes([hdr[i], hdr[i + 1], hdr[i + 2], hdr[i + 3]]);
    let (w, h) = (u16_at(4), u16_at(6));
    if &hdr[..4] != THUMB_MAGIC
        || u32_at(8) != src_size
        || body.len() != (w * h * 4) as usize
        || u32_at(12) != crc32(body)
    {
        return None;
    }
    let mut buf = metis_mesh_ui::theme_catalog::Pixels::new(w, h);
    buf.make_mut_bytes().copy_from_slice(body);
    Some(buf)
}

fn write_cached_thumb(
    file: &str,
    src_size: u32,
    thumb: &metis_mesh_ui::theme_catalog::Pixels,
    fs: &mut FlashFs,
) {
    let body = thumb.as_bytes();
    let mut out = Vec::with_capacity(THUMB_HEADER + body.len());
    out.extend_from_slice(THUMB_MAGIC);
    out.extend_from_slice(&(thumb.width() as u16).to_le_bytes());
    out.extend_from_slice(&(thumb.height() as u16).to_le_bytes());
    out.extend_from_slice(&src_size.to_le_bytes());
    out.extend_from_slice(&crc32(body).to_le_bytes());
    out.extend_from_slice(body);
    let _ = fs.mkdir(THUMB_DIR);
    let tmp = format!("{THUMB_DIR}/THUMB.TMP");
    let dst = thumb_path(file);
    let res = fs.write(&tmp, &out).and_then(|()| {
        let _ = fs.remove(&dst);
        fs.rename(&tmp, &dst)
    });
    if res.is_err() {
        let _ = fs.remove(&tmp);
    }
}

/// Drops the cached thumbnail for `file` (call when the wallpaper is replaced).
pub fn forget_thumb(file: &str, fs: &mut FlashFs) {
    let _ = fs.remove(&thumb_path(file));
}

/// Deletes cached thumbnails whose wallpaper is no longer installed.
pub fn prune_thumbs(installed: &[WallpaperEntry], fs: &mut FlashFs) {
    let Ok(entries) = fs.list(THUMB_DIR) else {
        return;
    };
    for e in entries {
        if e.is_dir {
            continue;
        }
        if !installed.iter().any(|w| w.filename.eq_ignore_ascii_case(&e.name)) {
            let _ = fs.remove(&thumb_path(&e.name));
        }
    }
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
            // FAT short names match case-insensitively, so no directory scan is needed.
            if let Ok(Some(raw)) = sd.read_file(&sd_path) {
                return Some(raw);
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
