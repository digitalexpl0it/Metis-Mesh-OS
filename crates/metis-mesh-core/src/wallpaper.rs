//! Desktop wallpaper helpers: FAT 8.3 identity, pretty labels, and PNG gates.
//!
//! Device paths: `/flash/WPAPER/` (primary) and `/sd/wpaper/` (manual + Market mirror).
//! Settings stores the 8.3 filename (`ALPINE.PNG`); the UI shows pretty labels for known stems.

use alloc::format;
use alloc::string::String;

use crate::png::{decode_png_rgb565, PngError, PngImage};

/// Exact desktop resolution (ST7789).
pub const WALLPAPER_W: u32 = 320;
pub const WALLPAPER_H: u32 = 240;

/// Reject hostile or accidental multi-megabyte drops (Market download cap is 128 KiB).
pub const MAX_WALLPAPER_BYTES: usize = 96 * 1024;

/// LittleFS directory under `/flash`.
pub const FLASH_DIR: &str = "WPAPER";

/// FAT 8.3 directory on microSD (`/sd/wpaper`).
pub const SD_DIR: &str = "wpaper";

/// Maps a stored filename (or legacy pretty name) to a display label.
pub fn pretty_label(stored: &str) -> String {
    let file = migrate_legacy_name(stored);
    let stem = strip_ext(&file);
    match stem.to_ascii_uppercase().as_str() {
        "ALPINE" => String::from("Alpine Mesh"),
        "ORBIT" => String::from("Deep Orbit"),
        "SIERRA" => String::from("Sierra Dusk"),
        "TOPO" => String::from("Topo Ridge"),
        "MESHCOL" => String::from("Mesh Color"),
        "PCBSCHEM" => String::from("PCB Schematic"),
        "PCBDARK" => String::from("PCB Dark"),
        "EWAVE" => String::from("Electro Wave"),
        "EWAVECOL" => String::from("Electro Wave Color"),
        "RADIOWAV" => String::from("Radio Waves"),
        "RWAVECOL" => String::from("Radio Wave Color"),
        "SOLARSYS" => String::from("Solar System"),
        "SNDWAVE" => String::from("Sound Wave"),
        _ => {
            if stem.is_empty() {
                file
            } else {
                String::from(stem)
            }
        }
    }
}

/// Normalizes Settings `bg_image_name` to a FAT 8.3 `.PNG` filename.
///
/// Accepts legacy pretty strings (`"Topo Ridge"`), stems (`"TOPO"`), or filenames.
pub fn migrate_legacy_name(name: &str) -> String {
    let t = name.trim();
    if t.is_empty() {
        return String::new();
    }
    let mapped = match t {
        "Alpine Mesh" | "alpine mesh" | "ALPINE MESH" => Some("ALPINE.PNG"),
        "Deep Orbit" | "deep orbit" | "DEEP ORBIT" => Some("ORBIT.PNG"),
        "Sierra Dusk" | "sierra dusk" | "SIERRA DUSK" => Some("SIERRA.PNG"),
        "Topo Ridge" | "topo ridge" | "TOPO RIDGE" => Some("TOPO.PNG"),
        "Mesh Color" | "mesh color" | "MESH COLOR" | "meshcolor" => Some("MESHCOL.PNG"),
        _ => None,
    };
    if let Some(f) = mapped {
        return String::from(f);
    }
    let upper = t.to_ascii_uppercase();
    if has_ext_ignore_case(&upper, ".PNG") {
        return normalize_83(&upper);
    }
    // Bare stem → STEM.PNG
    if upper.len() <= 8
        && upper
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return format!("{upper}.PNG");
    }
    upper
}

/// Validates a Market/SD wallpaper PNG: size cap + 320×240 decode.
pub fn validate_wallpaper_png(data: &[u8]) -> Result<(), PngError> {
    decode_wallpaper_rgb565(data).map(|_| ())
}

/// Decodes a wallpaper PNG to RGB565 after size + dimension gates.
pub fn decode_wallpaper_rgb565(data: &[u8]) -> Result<PngImage, PngError> {
    if data.len() > MAX_WALLPAPER_BYTES {
        return Err(PngError::TooLarge);
    }
    let img = decode_png_rgb565(data)?;
    if img.width != WALLPAPER_W || img.height != WALLPAPER_H {
        return Err(PngError::Unsupported("wallpaper must be 320x240"));
    }
    Ok(img)
}

fn normalize_83(upper_name: &str) -> String {
    let stem = strip_ext(upper_name);
    let stem: String = stem
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(8)
        .collect();
    if stem.is_empty() {
        String::from(upper_name)
    } else {
        format!("{stem}.PNG")
    }
}

fn strip_ext(name: &str) -> &str {
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name)
}

fn has_ext_ignore_case(name: &str, ext: &str) -> bool {
    name.len() >= ext.len() && name[name.len() - ext.len()..].eq_ignore_ascii_case(ext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_legacy_pretty_names() {
        assert_eq!(migrate_legacy_name("Topo Ridge"), "TOPO.PNG");
        assert_eq!(migrate_legacy_name("Alpine Mesh"), "ALPINE.PNG");
        assert_eq!(migrate_legacy_name("Deep Orbit"), "ORBIT.PNG");
        assert_eq!(migrate_legacy_name("Sierra Dusk"), "SIERRA.PNG");
        assert_eq!(migrate_legacy_name("Mesh Color"), "MESHCOL.PNG");
    }

    #[test]
    fn normalizes_stems_and_filenames() {
        assert_eq!(migrate_legacy_name("topo"), "TOPO.PNG");
        assert_eq!(migrate_legacy_name("ALPINE.PNG"), "ALPINE.PNG");
        assert_eq!(migrate_legacy_name("alpine.png"), "ALPINE.PNG");
    }

    #[test]
    fn pretty_labels_for_known_stems() {
        assert_eq!(pretty_label("ALPINE.PNG"), "Alpine Mesh");
        assert_eq!(pretty_label("PCBSCHEM.PNG"), "PCB Schematic");
        assert_eq!(pretty_label("rwavecol.png"), "Radio Wave Color");
        assert_eq!(pretty_label("SNDWAVE.PNG"), "Sound Wave");
        assert_eq!(pretty_label("Topo Ridge"), "Topo Ridge");
        assert_eq!(pretty_label("CUSTOM.PNG"), "CUSTOM");
    }

    #[test]
    fn rejects_oversized_payload() {
        let huge = alloc::vec![0u8; MAX_WALLPAPER_BYTES + 1];
        assert_eq!(validate_wallpaper_png(&huge), Err(PngError::TooLarge));
    }
}
