//! Copies persisted [`Settings`] to and from the Slint root window.
//!
//! Both the firmware and the desktop simulator use these two functions, so the saved
//! format and the UI can never drift apart. Hardware-owned state (the Q10 keyboard
//! backlight policy) is passed in explicitly instead of being read from the UI, because
//! the UI does not own it.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use metis_mesh_core::models::KeyboardBacklightMode;
use metis_mesh_core::settings::{Settings, BRIGHTNESS_MAX, BRIGHTNESS_MIN, SCREEN_TIMEOUT_MAX_IDX};
use slint::{Color, ComponentHandle, Model, SharedString};

use crate::{I18n, MetisMeshWindow, Theme};

/// Captures the current UI state. Out-of-range values are clamped so a bad property can
/// never produce a record the decoder would reject.
pub fn read_settings(ui: &MetisMeshWindow, kb_backlight: KeyboardBacklightMode) -> Settings {
    let theme = ui.global::<Theme>();
    let i18n = ui.global::<I18n>();
    let pinned_apps: Vec<String> = ui
        .get_pinned_apps()
        .iter()
        .take(8)
        .map(|app| app.id.to_string())
        .collect();
    Settings {
        node_name: ui.get_node_name().to_string(),
        use_24h: ui.get_use_24h(),
        gps_power_mode: metis_mesh_core::settings::gps_power_mode_from_label(
            ui.get_gps_power_mode().as_str(),
        ),
        gps_on: {
            let mode = metis_mesh_core::settings::gps_power_mode_from_label(
                ui.get_gps_power_mode().as_str(),
            );
            mode != 0
        },
        wifi_on: ui.get_wifi_on(),
        bt_on: ui.get_bt_on(),
        dnd_on: ui.get_dnd_on(),
        battery_saver: ui.get_battery_saver(),
        brightness: ui
            .get_brightness_step()
            .clamp(i32::from(BRIGHTNESS_MIN), i32::from(BRIGHTNESS_MAX)) as u8,
        kb_backlight,
        screen_timeout_idx: ui
            .get_screen_timeout_idx()
            .clamp(0, i32::from(SCREEN_TIMEOUT_MAX_IDX)) as u8,
        lock_when_screen_off: ui.get_lock_when_screen_off(),
        save_to_sd: ui.get_save_to_sd(),
        speaker_volume: ui.get_speaker_volume().clamp(0, 100) as u8,
        sound_dm: ui.get_sound_dm(),
        sound_mention: ui.get_sound_mention(),
        kb_key_click: ui.get_kb_key_click(),
        audio_chime: ui.get_audio_chime(),
        distance_miles: ui.get_distance_miles(),
        temp_fahrenheit: ui.get_temp_fahrenheit(),
        language: i18n.get_lang().to_string(),
        timezone: ui.get_timezone().to_string(),
        theme_accent: ui.get_theme_accent().to_string(),
        keep_chat_history: ui.get_keep_chat_history().to_string(),
        // User calibration UI removed; always persist the built-in curve (0 = default).
        battery_full_mv: 0,
        pinned_apps,
        text_size: theme.get_text_size().to_string(),
        light_mode: theme.get_light_mode(),
        high_contrast: theme.get_high_contrast(),
        accent_name: theme.get_accent_name().to_string(),
        bg_mode: theme.get_bg_mode().to_string(),
        bg_image_name: metis_mesh_core::wallpaper::migrate_legacy_name(
            theme.get_bg_image_name().as_str(),
        ),
        card_gradient: theme.get_card_gradient(),
        color_chat_bubbles: theme.get_color_chat_bubbles(),
        compact_messages: theme.get_compact_messages(),
        advert_on_boot: ui.get_advert_on_boot(),
        advert_flood_interval: ui.get_advert_flood_interval().to_string(),
        advert_zero_hop_interval: ui.get_advert_zero_hop_interval().to_string(),
        show_rf_card: ui.get_show_rf_card(),
        show_nodes_card: ui.get_show_nodes_card(),
        show_channels_card: ui.get_show_channels_card(),
        show_dms_card: ui.get_show_dms_card(),
        show_mentions_card: ui.get_show_mentions_card(),
        trackball_scroll_speed: ui.get_trackball_scroll_speed().clamp(1, 5) as u8,
        lora_preset: ui.get_lora_preset().to_string(),
        freq_mhz: ui.get_freq_mhz().to_string(),
        bw_khz: ui.get_bw_khz().to_string(),
        sf_val: ui.get_sf_val().to_string(),
        cr_val: ui.get_cr_val().to_string(),
        tx_dbm_str: ui.get_tx_dbm_str().to_string(),
        lora_preset_locked: ui.get_lora_preset_locked(),
        path_hash_bytes: ui.get_path_hash_bytes().clamp(1, 3) as u8,
        muted_convs_csv: ui.get_muted_convs_csv().to_string(),
        muted_mentions_csv: ui.get_muted_mentions_csv().to_string(),
        blocked_senders_csv: ui.get_blocked_senders_csv().to_string(),
        hide_device_name: ui.get_hide_device_name(),
        bg_solid_argb: theme.get_bg_solid_color().as_argb_encoded(),
        bg_grad_start_argb: theme.get_bg_grad_start().as_argb_encoded(),
        bg_grad_end_argb: theme.get_bg_grad_end().as_argb_encoded(),
        card_tint_argb: theme.get_card_tint_color().as_argb_encoded(),
        wifi_ssid: ui.get_wifi_ssid().to_string(),
        wifi_passphrase: ui.get_wifi_saved_passphrase().to_string(),
        bt_companion_ble: ui.get_bt_companion_ble(),
        bt_pin: ui.get_bt_pin().to_string(),
        theme_pack: ui.get_theme_pack().to_string(),
        signal_auto_discover: ui.get_signal_auto_discover(),
        signal_poll_mins: poll_label_to_mins(ui.get_signal_poll_interval().as_str()),
        map_night_mode: ui.get_map_night_mode(),
        map_topo: ui.get_map_topo(),
        pin_lock_enabled: ui.get_pin_lock_enabled(),
        unlock_pin_hash: ui.get_unlock_pin_hash().to_string(),
        unlock_pin_len: ui.get_unlock_pin_len().clamp(0, 8) as u8,
        unlock_pin_salt: ui.get_unlock_pin_salt().to_string(),
        unlock_pin_fails: ui.get_unlock_pin_fails().clamp(0, 255) as u8,
        unlock_pin_lockout_until: ui.get_unlock_pin_lockout_until().max(0) as u32,
        ward_upload_url: ui.get_ward_upload_url().to_string(),
        ward_upload_api_key: ui.get_ward_upload_api_key().to_string(),
        public_channel_visible: ui.get_public_channel_visible(),
    }
}

/// Signal poll interval label ("15 min") → minutes; unknown labels fall back to 5.
fn poll_label_to_mins(label: &str) -> u8 {
    match label.trim() {
        "1 min" => 1,
        "15 min" => 15,
        "30 min" => 30,
        _ => 5,
    }
}

/// Minutes → Signal poll interval label; only the UI-offered intervals exist.
fn poll_mins_to_label(mins: u8) -> &'static str {
    match mins {
        1 => "1 min",
        15 => "15 min",
        30 => "30 min",
        _ => "5 min",
    }
}

/// Pushes stored settings into the UI. Hardware side effects (backlight level, keyboard
/// backlight mode, audio volume) are the caller's responsibility; they read the same
/// `Settings` value.
pub fn apply_settings(ui: &MetisMeshWindow, s: &Settings) {
    let theme = ui.global::<Theme>();
    let i18n = ui.global::<I18n>();

    ui.set_node_name(SharedString::from(s.node_name.as_str()));
    ui.set_use_24h(s.use_24h);
    ui.set_gps_power_mode(SharedString::from(
        metis_mesh_core::settings::gps_power_mode_label(s.gps_power_mode),
    ));
    ui.set_gps_on(s.gps_power_mode != 0);
    ui.set_wifi_on(s.wifi_on);
    ui.set_bt_on(s.bt_on);
    ui.set_dnd_on(s.dnd_on);
    ui.set_battery_saver(s.battery_saver);
    ui.set_brightness_step(i32::from(s.brightness));
    ui.set_kb_light_label(SharedString::from(s.kb_backlight.label()));
    ui.set_screen_timeout_idx(i32::from(s.screen_timeout_idx));
    ui.set_lock_when_screen_off(s.lock_when_screen_off);
    ui.set_save_to_sd(s.save_to_sd);
    ui.set_speaker_volume(i32::from(s.speaker_volume));
    ui.set_sound_dm(s.sound_dm);
    ui.set_sound_mention(s.sound_mention);
    ui.set_kb_key_click(s.kb_key_click);
    ui.set_audio_chime(s.audio_chime);
    ui.set_distance_miles(s.distance_miles);
    ui.set_temp_fahrenheit(s.temp_fahrenheit);
    ui.set_language(SharedString::from(s.language.as_str()));
    i18n.set_lang(SharedString::from(s.language.as_str()));
    ui.set_timezone(SharedString::from(s.timezone.as_str()));
    ui.set_theme_accent(SharedString::from(s.theme_accent.as_str()));
    ui.set_keep_chat_history(SharedString::from(s.keep_chat_history.as_str()));
    theme.set_text_size(SharedString::from(s.text_size.as_str()));
    theme.set_light_mode(s.light_mode);
    theme.set_high_contrast(s.high_contrast);
    theme.set_accent_name(SharedString::from(s.accent_name.as_str()));
    theme.set_bg_mode(SharedString::from(s.bg_mode.as_str()));
    theme.set_bg_solid_color(Color::from_argb_encoded(s.bg_solid_argb));
    theme.set_bg_grad_start(Color::from_argb_encoded(s.bg_grad_start_argb));
    theme.set_bg_grad_end(Color::from_argb_encoded(s.bg_grad_end_argb));
    theme.set_bg_image_name(SharedString::from(
        metis_mesh_core::wallpaper::migrate_legacy_name(s.bg_image_name.as_str()).as_str(),
    ));
    theme.set_card_tint_color(Color::from_argb_encoded(s.card_tint_argb));
    theme.set_card_gradient(s.card_gradient);
    theme.set_color_chat_bubbles(s.color_chat_bubbles);
    theme.set_compact_messages(s.compact_messages);

    ui.set_advert_on_boot(s.advert_on_boot);
    ui.set_advert_flood_interval(SharedString::from(s.advert_flood_interval.as_str()));
    ui.set_advert_zero_hop_interval(SharedString::from(s.advert_zero_hop_interval.as_str()));
    ui.set_show_rf_card(s.show_rf_card);
    ui.set_show_nodes_card(s.show_nodes_card);
    ui.set_show_channels_card(s.show_channels_card);
    ui.set_show_dms_card(s.show_dms_card);
    ui.set_show_mentions_card(s.show_mentions_card);
    ui.set_trackball_scroll_speed(i32::from(s.trackball_scroll_speed.clamp(1, 5)));
    ui.set_lora_preset(SharedString::from(s.lora_preset.as_str()));
    ui.set_freq_mhz(SharedString::from(s.freq_mhz.as_str()));
    ui.set_bw_khz(SharedString::from(s.bw_khz.as_str()));
    ui.set_sf_val(SharedString::from(s.sf_val.as_str()));
    ui.set_cr_val(SharedString::from(s.cr_val.as_str()));
    ui.set_tx_dbm_str(SharedString::from(s.tx_dbm_str.as_str()));
    ui.set_lora_preset_locked(s.lora_preset_locked);
    ui.set_path_hash_bytes(i32::from(s.path_hash_bytes.clamp(1, 3)));
    ui.set_muted_convs_csv(SharedString::from(s.muted_convs_csv.as_str()));
    ui.set_muted_mentions_csv(SharedString::from(s.muted_mentions_csv.as_str()));
    ui.set_blocked_senders_csv(SharedString::from(s.blocked_senders_csv.as_str()));
    ui.set_hide_device_name(s.hide_device_name);
    ui.set_wifi_ssid(SharedString::from(s.wifi_ssid.as_str()));
    ui.set_wifi_saved_passphrase(SharedString::from(s.wifi_passphrase.as_str()));
    ui.set_bt_companion_ble(s.bt_companion_ble);
    ui.set_bt_pin(SharedString::from(if s.bt_pin.is_empty() { "123456" } else { s.bt_pin.as_str() }));
    ui.set_theme_pack(SharedString::from(s.theme_pack.as_str()));
    ui.set_signal_auto_discover(s.signal_auto_discover);
    ui.set_signal_poll_interval(SharedString::from(poll_mins_to_label(s.signal_poll_mins)));
    ui.set_map_night_mode(s.map_night_mode);
    ui.set_map_topo(s.map_topo);
    ui.set_pin_lock_enabled(s.pin_lock_enabled);
    ui.set_unlock_pin_hash(SharedString::from(s.unlock_pin_hash.as_str()));
    ui.set_unlock_pin_len(i32::from(s.unlock_pin_len));
    ui.set_unlock_pin_salt(SharedString::from(s.unlock_pin_salt.as_str()));
    ui.set_unlock_pin_fails(i32::from(s.unlock_pin_fails));
    ui.set_unlock_pin_lockout_until(s.unlock_pin_lockout_until as i32);
    ui.set_ward_upload_url(SharedString::from(s.ward_upload_url.as_str()));
    ui.set_ward_upload_api_key(SharedString::from(s.ward_upload_api_key.as_str()));
    ui.set_public_channel_visible(s.public_channel_visible);
}
