//! Copies persisted [`Settings`] to and from the Slint root window.
//!
//! Both the firmware and the desktop simulator use these two functions, so the saved
//! format and the UI can never drift apart. Hardware-owned state (the Q10 keyboard
//! backlight policy) is passed in explicitly instead of being read from the UI, because
//! the UI does not own it.

use alloc::string::ToString;

use metis_mesh_core::models::KeyboardBacklightMode;
use metis_mesh_core::settings::{Settings, BRIGHTNESS_MAX, BRIGHTNESS_MIN, SCREEN_TIMEOUT_MAX_IDX};
use slint::SharedString;

use crate::MetisMeshWindow;

/// Captures the current UI state. Out-of-range values are clamped so a bad property can
/// never produce a record the decoder would reject.
pub fn read_settings(ui: &MetisMeshWindow, kb_backlight: KeyboardBacklightMode) -> Settings {
    Settings {
        node_name: ui.get_node_name().to_string(),
        use_24h: ui.get_use_24h(),
        gps_on: ui.get_gps_on(),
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
        language: ui.get_language().to_string(),
        timezone: ui.get_timezone().to_string(),
        theme_accent: ui.get_theme_accent().to_string(),
        keep_chat_history: ui.get_keep_chat_history().to_string(),
        battery_cal_ref_pct: ui.get_battery_cal_ref_pct().clamp(0, 100) as u8,
    }
}

/// Pushes stored settings into the UI. Hardware side effects (backlight level, keyboard
/// backlight mode, audio volume) are the caller's responsibility; they read the same
/// `Settings` value.
pub fn apply_settings(ui: &MetisMeshWindow, s: &Settings) {
    ui.set_node_name(SharedString::from(s.node_name.as_str()));
    ui.set_use_24h(s.use_24h);
    ui.set_gps_on(s.gps_on);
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
    ui.set_timezone(SharedString::from(s.timezone.as_str()));
    ui.set_theme_accent(SharedString::from(s.theme_accent.as_str()));
    ui.set_keep_chat_history(SharedString::from(s.keep_chat_history.as_str()));
    ui.set_battery_cal_ref_pct(i32::from(s.battery_cal_ref_pct));
}
