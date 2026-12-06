//! Storage usage publishers and byte labels (extracted from `main` for L32R hygiene).

use alloc::format;
use alloc::string::String;

use metis_mesh_ui::MetisMeshWindow;
use slint::SharedString;

use crate::files;
use crate::flash_fs::FlashFs;
use crate::sd::SdService;

pub fn format_bytes_label(bytes: u64) -> String {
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

/// Shows the internal storage tile (browsable LittleFS volume).
#[inline(never)]
pub fn publish_flash_usage(ui: &MetisMeshWindow, flash: &mut FlashFs) {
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

#[inline(never)]
pub fn publish_sd_usage(ui: &MetisMeshWindow, service: Option<&mut SdService<'_, '_>>) {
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
