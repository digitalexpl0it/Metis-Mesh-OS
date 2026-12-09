//! Applies decoded external Language Packs (`.lpk`) and Theme Packs (`.theme`) to the Slint UI.
//!
//! Passing `None` resets to the built-in English strings or built-in OS theme.

use metis_mesh_core::lang_pack::LangPack;
use metis_mesh_core::theme_pack::ThemePack;
use slint::{Color, ComponentHandle, SharedString};

use crate::{I18n, MetisMeshWindow, Theme};

/// Applies a [`LangPack`] to the `I18n` Slint global. Any key not present in `pack` falls back
/// to the built-in English string. Passing `None` restores English defaults.
pub fn apply_lang_pack(ui: &MetisMeshWindow, pack: Option<&LangPack>) {
    let i18n = ui.global::<I18n>();
    let get = |key: &str, fallback: &str| -> SharedString {
        SharedString::from(pack.and_then(|p| p.get(key)).unwrap_or(fallback))
    };

    if let Some(p) = pack {
        i18n.set_lang(SharedString::from(p.name.as_str()));
    } else {
        i18n.set_lang(SharedString::from("English (US)"));
    }

    i18n.set_settings(get("settings", "Settings"));
    i18n.set_chats(get("chats", "Chats"));
    i18n.set_channels(get("channels", "Channels"));
    i18n.set_dms(get("dms", "DMs"));
    i18n.set_mentions(get("mentions", "Mentions"));
    i18n.set_contacts(get("contacts", "Contacts"));
    i18n.set_map(get("map", "Map"));

    i18n.set_sec_display_lock(get("sec-display-lock", "DISPLAY, LOCK & DEVICE"));
    i18n.set_profile_general(get("profile-general", "Profile & ID"));
    i18n.set_sub_profile(get("sub-profile", "Name, Advert, Key, QR"));
    i18n.set_radio_mesh(get("radio-mesh", "Radio & Mesh"));
    i18n.set_sub_radio(get("sub-radio", "LoRa, Routing, Signal"));
    i18n.set_contact_mgmt(get("contact-mgmt", "Contacts"));
    i18n.set_sub_contacts(get("sub-contacts", "Blocked, Favs, History"));
    i18n.set_connections(get("connections", "Connections"));
    i18n.set_display_theme(get("display-theme", "Display & Theme"));
    i18n.set_sub_display(get("sub-display", "Backlight, Timeout, Theme"));
    i18n.set_lock_screen(get("lock-screen", "Lock Screen"));
    i18n.set_sub_lock(get("sub-lock", "PIN, 3s Hold, Previews"));
    i18n.set_sound_keyboard(get("sound-keyboard", "Sound & Keys"));
    i18n.set_sub_sound(get("sub-sound", "I2S Chimes, Q10 KB Light"));
    i18n.set_clock_time_lang(get("clock-time-lang", "Clock & Lang"));
    i18n.set_sub_clock(get("sub-clock", "12h/24h, TZ, Language"));
    i18n.set_system(get("system", "System"));
    i18n.set_sub_system(get("sub-system", "History, SD, Backups, Reset"));
    i18n.set_battery_device(get("battery-device", "Battery & Device Info"));
    i18n.set_sub_battery(get(
        "sub-battery",
        "Battery Saver, SD Card, ESP32-S3 Firmware",
    ));

    i18n.set_clock_format(get("clock-format", "Clock Format"));
    i18n.set_gnss_sync(get("gnss-sync", "GNSS Sync"));
    i18n.set_gnss_sync_sub(get("gnss-sync-sub", "Auto-sync from GPS"));
    i18n.set_wifi_ntp_sub(get("wifi-ntp-sub", "Sync from saved Wi-Fi"));
    i18n.set_sync_now(get("sync-now", "Sync Now"));
    i18n.set_search_label(get("search-label", "Search"));
    i18n.set_set_label(get("set-label", "Set"));
    i18n.set_auto_clock_sub(get("auto-clock-sub", "Using automatic clock"));
    i18n.set_timezone(get("timezone", "Timezone"));
    i18n.set_manual_time(get("manual-time", "Manual Time Override"));
    i18n.set_sync_wifi_time(get("sync-wifi-time", "Sync Time from Saved Wi-Fi"));
    i18n.set_language_label(get("language-label", "Language"));
    i18n.set_select_language(get("select-language", "Select Language"));

    i18n.set_quick_settings(get("quick-settings", "Quick Settings"));
    i18n.set_type_message(get("type-message", "Type message…"));
    i18n.set_filter_all(get("filter-all", "All"));
    i18n.set_block_label(get("block-label", "Block"));
    i18n.set_delete_label(get("delete-label", "Delete"));
    i18n.set_unlock_hint(get("unlock-hint", "Swipe up or hold trackball 3s"));
}

/// Applies a [`ThemePack`] to the `Theme` Slint global. Passing `None` disables custom pack
/// overrides so the built-in OS theme takes effect.
///
/// When `apply_background` is `false` (boot / pack-list refresh), palette colors still update
/// but Settings-owned `bg_mode` / wallpaper / solid+gradient colors are left alone — otherwise
/// every theme pack's default `Gradient` would wipe the user's Image wallpaper after reboot.
/// Pass `true` only when the user just selected a different theme pack.
pub fn apply_theme_pack(ui: &MetisMeshWindow, pack: Option<&ThemePack>, apply_background: bool) {
    let theme = ui.global::<Theme>();
    let Some(p) = pack else {
        theme.set_custom_pack_active(false);
        return;
    };

    if let Some(v) = p.light_mode {
        theme.set_light_mode(v);
    }
    if let Some(v) = p.high_contrast {
        theme.set_high_contrast(v);
    }
    if let Some(v) = p.card_gradient {
        theme.set_card_gradient(v);
    }
    if apply_background {
        if let Some(ref s) = p.bg_mode {
            theme.set_bg_mode(SharedString::from(s.as_str()));
        }
        if let Some(ref s) = p.bg_image_name {
            theme.set_bg_image_name(SharedString::from(
                metis_mesh_core::wallpaper::migrate_legacy_name(s.as_str()).as_str(),
            ));
        }
        if let Some(c) = p.bg_solid {
            theme.set_bg_solid_color(Color::from_argb_encoded(c));
        }
        if let Some(c) = p.bg_grad_start {
            theme.set_bg_grad_start(Color::from_argb_encoded(c));
        }
        if let Some(c) = p.bg_grad_end {
            theme.set_bg_grad_end(Color::from_argb_encoded(c));
        }
    }
    if let Some(c) = p.card_tint {
        theme.set_card_tint_color(Color::from_argb_encoded(c));
    }

    theme.set_custom_bg_deep(Color::from_argb_encoded(p.bg_deep.unwrap_or(0xFF06080C)));
    theme.set_custom_bg_mid(Color::from_argb_encoded(p.bg_mid.unwrap_or(0xCC1C222E)));
    theme.set_custom_bg_top_bar(Color::from_argb_encoded(p.bg_top_bar.unwrap_or(0xB8000000)));
    theme.set_custom_rail_glass(Color::from_argb_encoded(p.rail_glass.unwrap_or(0xA8000000)));
    theme.set_custom_card_bg_hover(Color::from_argb_encoded(
        p.card_bg_hover.unwrap_or(0xB8000000),
    ));
    theme.set_custom_card_border(Color::from_argb_encoded(
        p.card_border.unwrap_or(0x24FFFFFF),
    ));
    theme.set_custom_dock_bg(Color::from_argb_encoded(p.dock_bg.unwrap_or(0xB8000000)));
    theme.set_custom_drawer_bg(Color::from_argb_encoded(p.drawer_bg.unwrap_or(0xF005070B)));
    theme.set_custom_text_primary(Color::from_argb_encoded(
        p.text_primary.unwrap_or(0xFFF1F5F9),
    ));
    theme.set_custom_text_secondary(Color::from_argb_encoded(
        p.text_secondary.unwrap_or(0xFF94A3B8),
    ));
    theme.set_custom_text_muted(Color::from_argb_encoded(p.text_muted.unwrap_or(0xFF64748B)));
    theme.set_custom_accent(Color::from_argb_encoded(p.accent.unwrap_or(0xFF38BDF8)));
    theme.set_custom_accent_soft(Color::from_argb_encoded(
        p.accent_soft.unwrap_or(0x331D4ED8),
    ));
    theme.set_custom_pack_active(true);
}
