//! Persisted device settings (`no_std` + `alloc`).
//!
//! Encoded as a small tag-length-value stream so the format can grow without breaking
//! older images:
//!
//! ```text
//! magic "MMST" | version u8 | { tag u8 | len u8 | value[len] }* | crc32 (LE, over all bytes before it)
//! ```
//!
//! * Unknown tags (written by a newer image) are skipped.
//! * Missing tags (written by an older image) keep their defaults.
//! * Out-of-range or non-UTF-8 values fall back to the default for that field only.
//! * A bad magic, bad CRC, or a version newer than [`SETTINGS_VERSION`] is rejected so
//!   the caller can start from defaults instead of trusting a half-written record.

use alloc::string::String;
use alloc::vec::Vec;

use crate::crc::crc32;
use crate::models::KeyboardBacklightMode;

pub const SETTINGS_MAGIC: [u8; 4] = *b"MMST";
pub const SETTINGS_VERSION: u8 = 1;

const MAX_NODE_NAME: usize = 32;
const MAX_LANGUAGE: usize = 24;
const MAX_TIMEZONE: usize = 40;
const MAX_ACCENT: usize = 24;
const MAX_HISTORY: usize = 16;
const MAX_PINNED_CSV: usize = 96;
/// Cap for persisted blocked-sender names CSV (TLV length is one byte).
const MAX_BLOCKED_CSV: usize = 240;
/// Max display-name length stored in the blocked-sender CSV.
const MAX_BLOCKED_NAME: usize = 32;
/// Max number of blocked sender names persisted across reboot.
pub const MAX_BLOCKED_SENDERS: usize = 16;
const MAX_SHORT_LABEL: usize = 24;
const MAX_WIFI_SSID: usize = 32;
const MAX_WIFI_PASSPHRASE: usize = 64;
/// Wardrive / NETWORK HTTPS POST URL (empty = upload disabled).
const MAX_WARD_UPLOAD_URL: usize = 128;
/// Optional `X-API-Key` for Wardrive upload.
const MAX_WARD_UPLOAD_KEY: usize = 64;
const MAX_BT_PIN: usize = 6;
const MAX_PIN_HASH: usize = 64;
const MAX_THEME_PACK: usize = 48;

/// Brightness steps accepted by the AW9364 driver (`1..=16`).
pub const BRIGHTNESS_MIN: u8 = 1;
pub const BRIGHTNESS_MAX: u8 = 16;
/// Screen timeout index: `0=30s, 1=60s, 2=2m, 3=5m, 4=10m, 5=Never`.
pub const SCREEN_TIMEOUT_MAX_IDX: u8 = 5;

#[derive(Clone, PartialEq, Eq)]
pub struct Settings {
    pub node_name: String,
    pub use_24h: bool,
    pub gps_on: bool,
    /// `0` = Off (standby), `1` = Balanced, `2` = High Accuracy. Kept in sync with `gps_on`.
    pub gps_power_mode: u8,
    pub wifi_on: bool,
    pub bt_on: bool,
    pub dnd_on: bool,
    pub battery_saver: bool,
    pub brightness: u8,
    pub kb_backlight: KeyboardBacklightMode,
    pub screen_timeout_idx: u8,
    pub lock_when_screen_off: bool,
    pub save_to_sd: bool,
    pub speaker_volume: u8,
    pub sound_dm: bool,
    pub sound_mention: bool,
    pub kb_key_click: bool,
    pub audio_chime: bool,
    pub distance_miles: bool,
    pub temp_fahrenheit: bool,
    pub language: String,
    pub timezone: String,
    pub theme_accent: String,
    pub keep_chat_history: String,
    /// Resting cell voltage (mV) the user saved as "100% full". `0` = uncalibrated.
    pub battery_full_mv: u32,
    pub pinned_apps: Vec<String>,
    pub text_size: String,
    pub light_mode: bool,
    pub high_contrast: bool,
    pub accent_name: String,
    pub bg_mode: String,
    pub bg_image_name: String,
    pub card_gradient: bool,
    pub color_chat_bubbles: bool,
    pub compact_messages: bool,
    pub advert_on_boot: bool,
    /// Auto Flood advert cadence: `"Off"`, `"1 day"`, `"2 days"`, or `"3 days"`.
    pub advert_flood_interval: String,
    /// Auto Zero-Hop advert cadence: `"Off"`, `"1 day"`, `"2 days"`, or `"3 days"`.
    pub advert_zero_hop_interval: String,
    pub show_rf_card: bool,
    pub show_nodes_card: bool,
    pub show_channels_card: bool,
    pub show_dms_card: bool,
    pub show_mentions_card: bool,
    /// Trackball scroll speed level (`1..=5`, default `3` = 1.5x).
    pub trackball_scroll_speed: u8,
    pub lora_preset: String,
    pub freq_mhz: String,
    pub bw_khz: String,
    pub sf_val: String,
    pub cr_val: String,
    pub tx_dbm_str: String,
    /// `true` once a LoRa preset has been auto-detected via GPS or manually chosen by the user.
    pub lora_preset_locked: bool,
    /// Preferred MeshCore Direct path hash size in bytes (`1..=3`). Matches repeater
    /// `path.hash.mode` + 1; used when seeding outbound Direct routes before a PATH reply.
    pub path_hash_bytes: u8,
    /// Comma-separated conversation IDs whose message alerts are muted (e.g. `"0,3"`).
    pub muted_convs_csv: String,
    /// Comma-separated channel IDs whose `@mention` alerts are muted (e.g. `"0"`).
    pub muted_mentions_csv: String,
    /// Comma-separated GrpTxt sender display names to ignore on `#Public` and joined channels.
    /// Name-based only (GrpTxt has no signed sender key); capped at [`MAX_BLOCKED_SENDERS`].
    pub blocked_senders_csv: String,
    /// Hide the node name from the top status bar.
    pub hide_device_name: bool,
    /// Custom theme solid background color (0xAARRGGBB).
    pub bg_solid_argb: u32,
    /// Custom theme gradient start color (0xAARRGGBB).
    pub bg_grad_start_argb: u32,
    /// Custom theme gradient end color (0xAARRGGBB).
    pub bg_grad_end_argb: u32,
    /// Custom theme card tint color (0xAARRGGBB).
    pub card_tint_argb: u32,
    /// Saved Wi-Fi SSID (empty when none configured).
    pub wifi_ssid: String,
    /// Saved WPA2/WPA3 passphrase for `wifi_ssid` (empty for open networks or unset).
    pub wifi_passphrase: String,
    /// Advertise the MeshCore BLE Companion service while Bluetooth LE is enabled.
    pub bt_companion_ble: bool,
    /// 6-digit BLE pairing PIN override (defaults to `"123456"`).
    pub bt_pin: String,
    /// Selected theme pack name (every theme, including the built-ins, is a pack).
    pub theme_pack: String,
    /// [`crate::theme::ov`] bits: which of `accent_name` / `card_tint_argb` / `card_gradient`
    /// override the selected theme.
    pub theme_override_mask: u8,
    /// Signal app: periodically send a Discover probe to refresh live RF stats.
    pub signal_auto_discover: bool,
    /// Signal app auto-probe interval in minutes (1, 5, 15, or 30).
    pub signal_poll_mins: u8,
    /// Maps app: invert tiles for night viewing.
    pub map_night_mode: bool,
    /// Maps app: prefer OpenTopoMap tiles over OpenStreetMap.
    pub map_topo: bool,
    /// Lock screen: require the unlock PIN to open the device.
    pub pin_lock_enabled: bool,
    /// Hex SHA-256 of the unlock PIN (empty = no PIN configured). The PIN itself is
    /// never persisted; hash candidates with [`unlock_pin_hash`] / [`unlock_pin_hash_v2`]
    /// and compare.
    pub unlock_pin_hash: String,
    /// Character count of the unlock PIN (4–8), or 0 when no PIN is set. Stored so
    /// the lock screen can auto-submit once the typed length matches — it is not a
    /// secret (the range is already public) and never includes the PIN itself.
    pub unlock_pin_len: u8,
    /// 16-byte TRNG salt as 32 lowercase hex chars (empty = legacy unsalted hash).
    pub unlock_pin_salt: String,
    /// Persisted wrong-PIN counter (survives reboot).
    pub unlock_pin_fails: u8,
    /// Unix time when PIN entry lockout ends (0 = none).
    pub unlock_pin_lockout_until: u32,
    /// Wardrive consent HTTPS upload endpoint (`https://…`, empty = disabled).
    pub ward_upload_url: String,
    /// Optional API key sent as `X-API-Key` on Wardrive upload.
    pub ward_upload_api_key: String,
    /// When false, `#Public` is hidden from the Channels inbox (Join #Public restores it).
    pub public_channel_visible: bool,
}

impl core::fmt::Debug for Settings {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Never print Wi-Fi / BT / unlock secrets via `{:?}`.
        f.debug_struct("Settings")
            .field("node_name", &self.node_name)
            .field("wifi_ssid", &self.wifi_ssid)
            .field(
                "wifi_passphrase",
                &if self.wifi_passphrase.is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .field(
                "bt_pin",
                &if self.bt_pin.is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .field(
                "unlock_pin_hash",
                &if self.unlock_pin_hash.is_empty() {
                    ""
                } else {
                    "<set>"
                },
            )
            .field(
                "unlock_pin_salt",
                &if self.unlock_pin_salt.is_empty() {
                    ""
                } else {
                    "<set>"
                },
            )
            .field("unlock_pin_len", &self.unlock_pin_len)
            .field("pin_lock_enabled", &self.pin_lock_enabled)
            .field("ward_upload_url", &self.ward_upload_url)
            .field(
                "ward_upload_api_key",
                &if self.ward_upload_api_key.is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .finish_non_exhaustive()
    }
}

/// Unlock passcode length bounds (characters), shared by Settings setup and
/// lock-screen entry so they can never drift apart.
pub const UNLOCK_PIN_MIN_LEN: usize = 4;
pub const UNLOCK_PIN_MAX_LEN: usize = 8;

/// A valid unlock passcode is [`UNLOCK_PIN_MIN_LEN`]..=[`UNLOCK_PIN_MAX_LEN`]
/// printable characters — letters, numbers and symbols (inner spaces allowed,
/// but not all-whitespace). It is a passcode, not a numeric-only PIN: on the
/// Q10 keyboard the top row produces letters unless ALT is held, so restricting
/// entry to digits would lock users out of codes they can actually type.
pub fn is_valid_unlock_pin(pin: &str) -> bool {
    let len = pin.chars().count();
    (UNLOCK_PIN_MIN_LEN..=UNLOCK_PIN_MAX_LEN).contains(&len)
        && pin.chars().all(|c| c.is_ascii_graphic() || c == ' ')
        && !pin.trim().is_empty()
}

/// Legacy unsalted unlock PIN hash (domain `metismesh-unlock-pin:`). Prefer
/// [`unlock_pin_hash_v2`] for new PINs.
pub fn unlock_pin_hash(pin: &str) -> String {
    pin_hash_hex(b"metismesh-unlock-pin:", b"", pin.as_bytes())
}

/// Salted unlock PIN hash (domain `metismesh-unlock-pin-v2:` || salt || pin).
/// `salt_hex` must be 32 lowercase hex chars (16 bytes); empty salt falls back to legacy.
pub fn unlock_pin_hash_v2(salt_hex: &str, pin: &str) -> String {
    if salt_hex.is_empty() {
        return unlock_pin_hash(pin);
    }
    pin_hash_hex(b"metismesh-unlock-pin-v2:", salt_hex.as_bytes(), pin.as_bytes())
}

fn pin_hash_hex(domain: &[u8], salt: &[u8], pin: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(domain);
    h.update(salt);
    h.update(pin);
    let digest = h.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        out.push(char::from_digit(u32::from(byte & 0x0F), 16).unwrap_or('0'));
    }
    out
}

/// Constant-time equality for equal-length ASCII hex digests (PIN hashes).
fn ct_eq_ascii(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// True when `candidate` matches the stored hash, trying v2(salt) then legacy.
/// Hash compares are length-checked then constant-time so a wrong PIN does not
/// short-circuit on the first differing nibble.
pub fn unlock_pin_matches(stored_hash: &str, salt_hex: &str, pin: &str) -> bool {
    if stored_hash.is_empty() {
        return false;
    }
    if !salt_hex.is_empty() {
        let v2 = unlock_pin_hash_v2(salt_hex, pin);
        if ct_eq_ascii(&v2, stored_hash) {
            return true;
        }
    }
    let legacy = unlock_pin_hash(pin);
    ct_eq_ascii(&legacy, stored_hash)
}

/// Returns `true` if `csv` (comma-separated decimal IDs) contains `id`.
pub fn csv_contains_id(csv: &str, id: i32) -> bool {
    csv.split(',').any(|tok| tok.trim().parse::<i32>() == Ok(id))
}

/// Returns a new CSV string with `id` added (`present == true`) or removed (`present == false`).
pub fn csv_set_id(csv: &str, id: i32, present: bool) -> String {
    let mut ids: Vec<i32> = csv
        .split(',')
        .filter_map(|tok| tok.trim().parse::<i32>().ok())
        .filter(|&v| v != id)
        .collect();
    if present {
        ids.push(id);
    }
    ids.sort_unstable();
    ids.dedup();
    let mut out = String::new();
    for (i, v) in ids.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = core::fmt::write(&mut out, format_args!("{v}"));
    }
    out
}

/// Canonical key for blocked-sender matching: trim + strip emoji scalars so the
/// chat UI display name (`sender-name`, emoji moved to images) still matches the
/// raw MeshCore wire name used on RX.
pub fn sender_block_key(name: &str) -> String {
    let stripped = crate::emoji::split_emoji_keys(name).text;
    let trimmed = stripped.trim();
    if !trimmed.is_empty() {
        return String::from(trimmed);
    }
    // Emoji-only (or empty-after-strip) names: keep the raw trimmed form so we
    // can still block and match on the wire string.
    String::from(name.trim())
}

/// Returns `true` if `name` matches an entry in the blocked-sender list.
#[inline]
pub fn is_blocked_sender(list: &[String], name: &str) -> bool {
    let key = sender_block_key(name);
    !key.is_empty() && list.iter().any(|s| sender_block_key(s) == key)
}

/// Parses `blocked_senders_csv` into a capped name list (trims tokens, drops empties).
pub fn blocked_senders_from_csv(csv: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in csv.split(',') {
        let name = tok.trim();
        if name.is_empty() {
            continue;
        }
        let clamped = if name.len() > MAX_BLOCKED_NAME {
            &name[..MAX_BLOCKED_NAME]
        } else {
            name
        };
        if out.iter().any(|s| s == clamped) {
            continue;
        }
        out.push(String::from(clamped));
        if out.len() >= MAX_BLOCKED_SENDERS {
            break;
        }
    }
    out
}

/// Serialises blocked sender names for Settings persistence (respects name/count/CSV caps).
pub fn blocked_senders_to_csv(names: &[String]) -> String {
    let mut out = String::new();
    for name in names.iter().take(MAX_BLOCKED_SENDERS) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let clamped = if trimmed.len() > MAX_BLOCKED_NAME {
            &trimmed[..MAX_BLOCKED_NAME]
        } else {
            trimmed
        };
        let next_len = out.len() + clamped.len() + if out.is_empty() { 0 } else { 1 };
        if next_len > MAX_BLOCKED_CSV {
            break;
        }
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(clamped);
    }
    out
}

/// Adds `name` to the blocked-sender CSV (no-op for empty / already present / over cap).
pub fn blocked_senders_csv_add(csv: &str, name: &str) -> String {
    let mut list = blocked_senders_from_csv(csv);
    let key = sender_block_key(name);
    if key.is_empty() {
        return blocked_senders_to_csv(&list);
    }
    let clamped = if key.len() > MAX_BLOCKED_NAME {
        String::from(&key[..MAX_BLOCKED_NAME])
    } else {
        key
    };
    if !list.iter().any(|s| sender_block_key(s) == sender_block_key(&clamped))
        && list.len() < MAX_BLOCKED_SENDERS
    {
        list.push(clamped);
    }
    blocked_senders_to_csv(&list)
}

/// Removes `name` from the blocked-sender CSV.
pub fn blocked_senders_csv_remove(csv: &str, name: &str) -> String {
    let key = sender_block_key(name);
    let list: Vec<String> = blocked_senders_from_csv(csv)
        .into_iter()
        .filter(|s| sender_block_key(s) != key)
        .collect();
    blocked_senders_to_csv(&list)
}

impl Default for Settings {
    /// Matches the defaults declared in `ui/settings_view.slint` and `ui/main.slint`.
    fn default() -> Self {
        Self {
            node_name: String::from("Metis"),
            use_24h: false,
            gps_on: true,
            gps_power_mode: 1, // Balanced
            wifi_on: false,
            bt_on: false,
            dnd_on: false,
            battery_saver: false,
            brightness: 12,
            kb_backlight: KeyboardBacklightMode::Auto,
            screen_timeout_idx: 1,
            lock_when_screen_off: true,
            save_to_sd: false,
            speaker_volume: 75,
            sound_dm: true,
            sound_mention: true,
            kb_key_click: false,
            audio_chime: true,
            distance_miles: true,
            temp_fahrenheit: true,
            language: String::from("English (US)"),
            timezone: String::from("America/Los_Angeles (UTC-8)"),
            theme_accent: String::from("Cyan Steel"),
            keep_chat_history: String::from("Forever"),
            battery_full_mv: 0,
            pinned_apps: alloc::vec![
                String::from("chat"),
                String::from("contacts"),
                String::from("map"),
                String::from("settings"),
            ],
            text_size: String::from("Large"),
            light_mode: false,
            high_contrast: false,
            accent_name: String::from("Cyan"),
            bg_mode: String::from(crate::theme::bg::THEME),
            bg_image_name: String::from("TOPO.PNG"),
            card_gradient: true,
            color_chat_bubbles: true,
            compact_messages: false,
            advert_on_boot: false,
            advert_flood_interval: String::from("Off"),
            advert_zero_hop_interval: String::from("Off"),
            show_rf_card: true,
            show_nodes_card: true,
            show_channels_card: true,
            show_dms_card: true,
            show_mentions_card: true,
            trackball_scroll_speed: 3,
            lora_preset: String::from("USA/Canada (Rec)"),
            freq_mhz: String::from("910.525"),
            bw_khz: String::from("62.5"),
            sf_val: String::from("7"),
            cr_val: String::from("5"),
            tx_dbm_str: String::from("22"),
            lora_preset_locked: false,
            // Prefer 3-byte hashes to reduce Flood/Direct 1-byte collisions on busy meshes.
            path_hash_bytes: 3,
            muted_convs_csv: String::new(),
            muted_mentions_csv: String::new(),
            blocked_senders_csv: String::new(),
            hide_device_name: false,
            bg_solid_argb: 0xFF0E_2140,
            bg_grad_start_argb: 0xFF16_335E,
            bg_grad_end_argb: 0xFF08_1224,
            card_tint_argb: 0xCC0D_1D38,
            wifi_ssid: String::new(),
            wifi_passphrase: String::new(),
            bt_companion_ble: true,
            bt_pin: String::from("123456"),
            theme_pack: String::from(crate::theme::DEFAULT_THEME),
            theme_override_mask: 0,
            signal_auto_discover: false,
            signal_poll_mins: 5,
            map_night_mode: true,
            map_topo: false,
            pin_lock_enabled: false,
            unlock_pin_hash: String::new(),
            unlock_pin_len: 0,
            unlock_pin_salt: String::new(),
            unlock_pin_fails: 0,
            unlock_pin_lockout_until: 0,
            // Default self-test endpoint (allowlisted + leaf-pinned in net_market).
            ward_upload_url: String::from("https://httpbin.org/post"),
            ward_upload_api_key: String::new(),
            public_channel_visible: true,
        }
    }
}

/// Debounces settings writes so a burst of slider moves costs one flash erase.
///
/// Call [`SettingsDebouncer::observe`] with a fresh snapshot of the UI state on a steady
/// cadence (for example every 250 ms). It returns `Some(settings)` once the snapshot has
/// stayed unchanged for `delay_ms` and differs from what was last saved. The caller then
/// writes it and calls [`SettingsDebouncer::on_saved`]. If the write fails, the debouncer
/// retries after another `delay_ms` without spamming flash.
#[derive(Debug)]
pub struct SettingsDebouncer {
    saved: Settings,
    observed: Settings,
    /// When the observed value last changed, or when the last attempt was made.
    changed_at: Option<u64>,
    delay_ms: u64,
}

impl SettingsDebouncer {
    /// `initial` is the value currently on flash (or the defaults if none).
    pub fn new(initial: Settings, delay_ms: u64) -> Self {
        Self {
            observed: initial.clone(),
            saved: initial,
            changed_at: None,
            delay_ms,
        }
    }

    pub fn observe(&mut self, now_ms: u64, current: &Settings) -> Option<Settings> {
        if current != &self.observed {
            self.observed = current.clone();
            self.changed_at = Some(now_ms);
        }
        if self.observed == self.saved {
            self.changed_at = None;
            return None;
        }
        match self.changed_at {
            Some(t) if now_ms.saturating_sub(t) >= self.delay_ms => {
                // Reopen the window so a failed write is retried after one more delay.
                self.changed_at = Some(now_ms);
                Some(self.observed.clone())
            }
            _ => None,
        }
    }

    /// Records that the last value returned by [`observe`](Self::observe) reached flash.
    pub fn on_saved(&mut self) {
        self.saved = self.observed.clone();
        self.changed_at = None;
    }

    /// The value most recently confirmed on flash.
    pub fn saved(&self) -> &Settings {
        &self.saved
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsError {
    Truncated,
    BadMagic,
    BadCrc,
    /// Written by a newer image; refuse rather than guess at its meaning.
    TooNew(u8),
}

// Tag assignments are part of the on-flash format. Never reuse or renumber a tag.
mod tag {
    pub const NODE_NAME: u8 = 1;
    pub const USE_24H: u8 = 2;
    pub const GPS_ON: u8 = 3;
    pub const WIFI_ON: u8 = 4;
    pub const BT_ON: u8 = 5;
    pub const DND_ON: u8 = 6;
    pub const BATTERY_SAVER: u8 = 7;
    pub const BRIGHTNESS: u8 = 8;
    pub const KB_BACKLIGHT: u8 = 9;
    pub const SCREEN_TIMEOUT: u8 = 10;
    pub const LOCK_WHEN_OFF: u8 = 11;
    pub const SAVE_TO_SD: u8 = 12;
    pub const SPEAKER_VOLUME: u8 = 13;
    pub const SOUND_DM: u8 = 14;
    pub const SOUND_MENTION: u8 = 15;
    pub const KB_KEY_CLICK: u8 = 16;
    pub const AUDIO_CHIME: u8 = 17;
    pub const DISTANCE_MILES: u8 = 18;
    pub const TEMP_FAHRENHEIT: u8 = 19;
    pub const LANGUAGE: u8 = 20;
    pub const TIMEZONE: u8 = 21;
    pub const THEME_ACCENT: u8 = 22;
    pub const KEEP_CHAT_HISTORY: u8 = 23;
    // 24 was `battery_cal_ref_pct` (percent-based calibration). Retired: never reuse it.
    pub const BATTERY_FULL_MV: u8 = 58;
    pub const PINNED_APPS: u8 = 25;
    pub const TEXT_SIZE: u8 = 26;
    pub const LIGHT_MODE: u8 = 27;
    pub const HIGH_CONTRAST: u8 = 28;
    pub const ACCENT_NAME: u8 = 29;
    pub const BG_MODE: u8 = 30;
    pub const BG_IMAGE_NAME: u8 = 31;
    pub const CARD_GRADIENT: u8 = 32;
    pub const COLOR_CHAT_BUBBLES: u8 = 33;
    pub const COMPACT_MESSAGES: u8 = 34;
    pub const ADVERT_ON_BOOT: u8 = 35;
    pub const ADVERT_FLOOD_INTERVAL: u8 = 36;
    pub const ADVERT_ZERO_HOP_INTERVAL: u8 = 37;
    pub const SHOW_RF_CARD: u8 = 38;
    pub const SHOW_NODES_CARD: u8 = 39;
    pub const SHOW_CHANNELS_CARD: u8 = 40;
    pub const SHOW_DMS_CARD: u8 = 41;
    pub const SHOW_MENTIONS_CARD: u8 = 42;
    pub const TRACKBALL_SCROLL_SPEED: u8 = 43;
    pub const LORA_PRESET: u8 = 44;
    pub const FREQ_MHZ: u8 = 45;
    pub const BW_KHZ: u8 = 46;
    pub const SF_VAL: u8 = 47;
    pub const CR_VAL: u8 = 48;
    pub const TX_DBM_STR: u8 = 49;
    pub const LORA_PRESET_LOCKED: u8 = 50;
    pub const PATH_HASH_BYTES: u8 = 76;
    pub const MUTED_CONVS_CSV: u8 = 51;
    pub const MUTED_MENTIONS_CSV: u8 = 52;
    pub const HIDE_DEVICE_NAME: u8 = 53;
    pub const BG_SOLID_ARGB: u8 = 54;
    pub const BG_GRAD_START_ARGB: u8 = 55;
    pub const BG_GRAD_END_ARGB: u8 = 56;
    pub const CARD_TINT_ARGB: u8 = 57;
    pub const WIFI_SSID: u8 = 59;
    pub const WIFI_PASSPHRASE: u8 = 60;
    pub const BT_COMPANION_BLE: u8 = 61;
    pub const BT_PIN: u8 = 62;
    pub const THEME_PACK: u8 = 63;
    pub const SIGNAL_AUTO_DISCOVER: u8 = 64;
    pub const SIGNAL_POLL_MINS: u8 = 65;
    pub const MAP_NIGHT_MODE: u8 = 66;
    pub const MAP_TOPO: u8 = 67;
    pub const PIN_LOCK_ENABLED: u8 = 68;
    pub const UNLOCK_PIN_HASH: u8 = 69;
    pub const UNLOCK_PIN_LEN: u8 = 70;
    pub const UNLOCK_PIN_SALT: u8 = 71;
    pub const UNLOCK_PIN_FAILS: u8 = 72;
    pub const UNLOCK_PIN_LOCKOUT_UNTIL: u8 = 73;
    pub const BLOCKED_SENDERS_CSV: u8 = 74;
    pub const GPS_POWER_MODE: u8 = 75;
    pub const WARD_UPLOAD_URL: u8 = 77;
    pub const WARD_UPLOAD_API_KEY: u8 = 78;
    pub const PUBLIC_CHANNEL_VISIBLE: u8 = 79;
    pub const THEME_OVERRIDE_MASK: u8 = 80;
}

/// UI / Settings labels for [`Settings::gps_power_mode`].
pub fn gps_power_mode_label(mode: u8) -> &'static str {
    match mode {
        0 => "Off",
        2 => "High Accuracy",
        _ => "Balanced",
    }
}

/// Parses a GNSS power-mode label into the persisted `u8` (unknown → Balanced).
pub fn gps_power_mode_from_label(label: &str) -> u8 {
    if label.eq_ignore_ascii_case("Off") {
        0
    } else if label.eq_ignore_ascii_case("High Accuracy") || label.eq_ignore_ascii_case("High") {
        2
    } else {
        1
    }
}

impl Settings {
    /// Serialises the settings into a self-checking record.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(160);
        out.extend_from_slice(&SETTINGS_MAGIC);
        out.push(SETTINGS_VERSION);

        put_str(&mut out, tag::NODE_NAME, &self.node_name, MAX_NODE_NAME);
        put_bool(&mut out, tag::USE_24H, self.use_24h);
        put_bool(&mut out, tag::GPS_ON, self.gps_on);
        put_u8(&mut out, tag::GPS_POWER_MODE, self.gps_power_mode.min(2));
        put_bool(&mut out, tag::WIFI_ON, self.wifi_on);
        put_bool(&mut out, tag::BT_ON, self.bt_on);
        put_bool(&mut out, tag::DND_ON, self.dnd_on);
        put_bool(&mut out, tag::BATTERY_SAVER, self.battery_saver);
        put_u8(&mut out, tag::BRIGHTNESS, self.brightness);
        put_u8(&mut out, tag::KB_BACKLIGHT, kb_to_u8(self.kb_backlight));
        put_u8(&mut out, tag::SCREEN_TIMEOUT, self.screen_timeout_idx);
        put_bool(&mut out, tag::LOCK_WHEN_OFF, self.lock_when_screen_off);
        put_bool(&mut out, tag::SAVE_TO_SD, self.save_to_sd);
        put_u8(&mut out, tag::SPEAKER_VOLUME, self.speaker_volume);
        put_bool(&mut out, tag::SOUND_DM, self.sound_dm);
        put_bool(&mut out, tag::SOUND_MENTION, self.sound_mention);
        put_bool(&mut out, tag::KB_KEY_CLICK, self.kb_key_click);
        put_bool(&mut out, tag::AUDIO_CHIME, self.audio_chime);
        put_bool(&mut out, tag::DISTANCE_MILES, self.distance_miles);
        put_bool(&mut out, tag::TEMP_FAHRENHEIT, self.temp_fahrenheit);
        put_str(&mut out, tag::LANGUAGE, &self.language, MAX_LANGUAGE);
        put_str(&mut out, tag::TIMEZONE, &self.timezone, MAX_TIMEZONE);
        put_str(&mut out, tag::THEME_ACCENT, &self.theme_accent, MAX_ACCENT);
        put_str(&mut out, tag::KEEP_CHAT_HISTORY, &self.keep_chat_history, MAX_HISTORY);
        put_u32(&mut out, tag::BATTERY_FULL_MV, self.battery_full_mv);
        let pinned_csv = self.pinned_apps.join(",");
        put_str(&mut out, tag::PINNED_APPS, &pinned_csv, MAX_PINNED_CSV);
        put_str(&mut out, tag::TEXT_SIZE, &self.text_size, MAX_SHORT_LABEL);
        put_bool(&mut out, tag::LIGHT_MODE, self.light_mode);
        put_bool(&mut out, tag::HIGH_CONTRAST, self.high_contrast);
        put_str(&mut out, tag::ACCENT_NAME, &self.accent_name, MAX_ACCENT);
        put_str(&mut out, tag::BG_MODE, &self.bg_mode, MAX_SHORT_LABEL);
        put_str(&mut out, tag::BG_IMAGE_NAME, &self.bg_image_name, MAX_SHORT_LABEL);
        put_bool(&mut out, tag::CARD_GRADIENT, self.card_gradient);
        put_bool(&mut out, tag::COLOR_CHAT_BUBBLES, self.color_chat_bubbles);
        put_bool(&mut out, tag::COMPACT_MESSAGES, self.compact_messages);
        put_bool(&mut out, tag::ADVERT_ON_BOOT, self.advert_on_boot);
        put_str(&mut out, tag::ADVERT_FLOOD_INTERVAL, &self.advert_flood_interval, MAX_SHORT_LABEL);
        put_str(&mut out, tag::ADVERT_ZERO_HOP_INTERVAL, &self.advert_zero_hop_interval, MAX_SHORT_LABEL);
        put_bool(&mut out, tag::SHOW_RF_CARD, self.show_rf_card);
        put_bool(&mut out, tag::SHOW_NODES_CARD, self.show_nodes_card);
        put_bool(&mut out, tag::SHOW_CHANNELS_CARD, self.show_channels_card);
        put_bool(&mut out, tag::SHOW_DMS_CARD, self.show_dms_card);
        put_bool(&mut out, tag::SHOW_MENTIONS_CARD, self.show_mentions_card);
        put_u8(&mut out, tag::TRACKBALL_SCROLL_SPEED, self.trackball_scroll_speed.clamp(1, 5));
        put_str(&mut out, tag::LORA_PRESET, &self.lora_preset, MAX_TIMEZONE);
        put_str(&mut out, tag::FREQ_MHZ, &self.freq_mhz, MAX_HISTORY);
        put_str(&mut out, tag::BW_KHZ, &self.bw_khz, MAX_HISTORY);
        put_str(&mut out, tag::SF_VAL, &self.sf_val, MAX_HISTORY);
        put_str(&mut out, tag::CR_VAL, &self.cr_val, MAX_HISTORY);
        put_str(&mut out, tag::TX_DBM_STR, &self.tx_dbm_str, MAX_HISTORY);
        put_bool(&mut out, tag::LORA_PRESET_LOCKED, self.lora_preset_locked);
        put_u8(
            &mut out,
            tag::PATH_HASH_BYTES,
            self.path_hash_bytes.clamp(1, 3),
        );
        put_str(&mut out, tag::MUTED_CONVS_CSV, &self.muted_convs_csv, MAX_PINNED_CSV);
        put_str(&mut out, tag::MUTED_MENTIONS_CSV, &self.muted_mentions_csv, MAX_PINNED_CSV);
        put_str(
            &mut out,
            tag::BLOCKED_SENDERS_CSV,
            &self.blocked_senders_csv,
            MAX_BLOCKED_CSV,
        );
        put_bool(&mut out, tag::HIDE_DEVICE_NAME, self.hide_device_name);
        put_u32(&mut out, tag::BG_SOLID_ARGB, self.bg_solid_argb);
        put_u32(&mut out, tag::BG_GRAD_START_ARGB, self.bg_grad_start_argb);
        put_u32(&mut out, tag::BG_GRAD_END_ARGB, self.bg_grad_end_argb);
        put_u32(&mut out, tag::CARD_TINT_ARGB, self.card_tint_argb);
        put_str(&mut out, tag::WIFI_SSID, &self.wifi_ssid, MAX_WIFI_SSID);
        put_str(&mut out, tag::WIFI_PASSPHRASE, &self.wifi_passphrase, MAX_WIFI_PASSPHRASE);
        put_bool(&mut out, tag::BT_COMPANION_BLE, self.bt_companion_ble);
        put_str(&mut out, tag::BT_PIN, &self.bt_pin, MAX_BT_PIN);
        put_str(&mut out, tag::THEME_PACK, &self.theme_pack, MAX_THEME_PACK);
        put_u8(
            &mut out,
            tag::THEME_OVERRIDE_MASK,
            self.theme_override_mask & crate::theme::ov::ALL,
        );
        put_bool(&mut out, tag::SIGNAL_AUTO_DISCOVER, self.signal_auto_discover);
        put_u8(&mut out, tag::SIGNAL_POLL_MINS, self.signal_poll_mins);
        put_bool(&mut out, tag::MAP_NIGHT_MODE, self.map_night_mode);
        put_bool(&mut out, tag::MAP_TOPO, self.map_topo);
        put_bool(&mut out, tag::PIN_LOCK_ENABLED, self.pin_lock_enabled);
        put_str(&mut out, tag::UNLOCK_PIN_HASH, &self.unlock_pin_hash, MAX_PIN_HASH);
        put_u8(&mut out, tag::UNLOCK_PIN_LEN, self.unlock_pin_len);
        put_str(&mut out, tag::UNLOCK_PIN_SALT, &self.unlock_pin_salt, 32);
        put_u8(&mut out, tag::UNLOCK_PIN_FAILS, self.unlock_pin_fails);
        put_u32(&mut out, tag::UNLOCK_PIN_LOCKOUT_UNTIL, self.unlock_pin_lockout_until);
        put_str(
            &mut out,
            tag::WARD_UPLOAD_URL,
            &self.ward_upload_url,
            MAX_WARD_UPLOAD_URL,
        );
        put_str(
            &mut out,
            tag::WARD_UPLOAD_API_KEY,
            &self.ward_upload_api_key,
            MAX_WARD_UPLOAD_KEY,
        );
        put_bool(
            &mut out,
            tag::PUBLIC_CHANNEL_VISIBLE,
            self.public_channel_visible,
        );

        let crc = crc32(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// Parses a record produced by [`Settings::encode`] (or an older/newer image).
    pub fn decode(bytes: &[u8]) -> Result<Self, SettingsError> {
        // magic + version + crc is the smallest possible record.
        if bytes.len() < 4 + 1 + 4 {
            return Err(SettingsError::Truncated);
        }
        if bytes[..4] != SETTINGS_MAGIC {
            return Err(SettingsError::BadMagic);
        }
        let (body, crc_bytes) = bytes.split_at(bytes.len() - 4);
        let stored = u32::from_le_bytes([crc_bytes[0], crc_bytes[1], crc_bytes[2], crc_bytes[3]]);
        if crc32(body) != stored {
            return Err(SettingsError::BadCrc);
        }
        let version = body[4];
        if version > SETTINGS_VERSION {
            return Err(SettingsError::TooNew(version));
        }

        let mut s = Settings::default();
        let mut saw_gps_power_mode = false;
        let mut saw_theme_mask = false;
        // Absent tags must read as the legacy (pre-tag) values, not the new defaults.
        s.theme_pack.clear();
        let mut pos = 5;
        while pos + 2 <= body.len() {
            let t = body[pos];
            let len = usize::from(body[pos + 1]);
            pos += 2;
            if pos + len > body.len() {
                return Err(SettingsError::Truncated);
            }
            let value = &body[pos..pos + len];
            pos += len;
            if t == tag::GPS_POWER_MODE {
                saw_gps_power_mode = true;
            }
            if t == tag::THEME_OVERRIDE_MASK {
                saw_theme_mask = true;
            }
            s.apply_tag(t, value);
        }
        if !saw_theme_mask {
            s.migrate_legacy_theme();
        }
        if s.theme_pack.is_empty() {
            s.theme_pack = String::from(crate::theme::DEFAULT_THEME);
        }
        // Pre-tag-75 records only had `gps_on`; derive mode from it.
        if !saw_gps_power_mode {
            s.gps_power_mode = if s.gps_on { 1 } else { 0 };
        } else {
            s.gps_on = s.gps_power_mode != 0;
        }
        Ok(s)
    }

    /// One-time upgrade of records written before themes became packs (no override-mask tag):
    /// the old preset name picks a built-in pack, a `"Custom"` look keeps its edits as
    /// overrides, and the old default background follows the theme again.
    fn migrate_legacy_theme(&mut self) {
        use crate::theme::{accent_swatch, bg, legacy_preset_to_pack, ov, DEFAULT_THEME};
        let custom = self.theme_pack.is_empty() && self.theme_accent == "Custom";
        if self.theme_pack.is_empty() {
            let pack = if custom {
                if self.light_mode { "Daylight Crisp" } else { DEFAULT_THEME }
            } else {
                legacy_preset_to_pack(&self.theme_accent).unwrap_or(DEFAULT_THEME)
            };
            self.theme_pack = String::from(pack);
        }
        let mut mask = 0u8;
        if custom {
            if accent_swatch(&self.accent_name, self.light_mode).is_some() {
                mask |= ov::ACCENT;
            }
            if !self.light_mode && self.card_tint_argb != Settings::default().card_tint_argb {
                mask |= ov::CARD_TINT;
            }
            if !self.card_gradient {
                mask |= ov::CARD_GRADIENT;
            }
        } else if matches!(self.bg_mode.as_str(), "Gradient" | "Color" | "") {
            self.bg_mode = String::from(bg::THEME);
        }
        if self.theme_pack == "High Contrast" {
            // The pack itself is high contrast; the accessibility override stays off.
            self.high_contrast = false;
        }
        self.theme_override_mask = mask;
    }

    /// Theme preferences slice used by [`crate::theme::resolve`].
    pub fn theme_prefs(&self) -> crate::theme::ThemePrefs {
        crate::theme::ThemePrefs {
            theme_pack: self.theme_pack.clone(),
            override_mask: self.theme_override_mask,
            accent_name: self.accent_name.clone(),
            card_tint: self.card_tint_argb,
            card_gradient: self.card_gradient,
            bg_mode: self.bg_mode.clone(),
            bg_solid: self.bg_solid_argb,
            bg_grad_start: self.bg_grad_start_argb,
            bg_grad_end: self.bg_grad_end_argb,
            bg_image_name: self.bg_image_name.clone(),
            high_contrast: self.high_contrast,
        }
    }

    /// Stores theme preferences back into the persisted fields.
    pub fn set_theme_prefs(&mut self, p: &crate::theme::ThemePrefs) {
        self.theme_pack = p.theme_pack.clone();
        self.theme_override_mask = p.override_mask & crate::theme::ov::ALL;
        self.accent_name = p.accent_name.clone();
        self.card_tint_argb = p.card_tint;
        self.card_gradient = p.card_gradient;
        self.bg_mode = p.bg_mode.clone();
        self.bg_solid_argb = p.bg_solid;
        self.bg_grad_start_argb = p.bg_grad_start;
        self.bg_grad_end_argb = p.bg_grad_end;
        self.bg_image_name = p.bg_image_name.clone();
        self.high_contrast = p.high_contrast;
        // Older firmware reads the preset label; keep it meaningful on downgrade.
        self.theme_accent = p.theme_pack.clone();
    }

    fn apply_tag(&mut self, t: u8, v: &[u8]) {
        match t {
            tag::NODE_NAME => set_str(&mut self.node_name, v, MAX_NODE_NAME),
            tag::USE_24H => set_bool(&mut self.use_24h, v),
            tag::GPS_ON => set_bool(&mut self.gps_on, v),
            tag::GPS_POWER_MODE => {
                if let Some(m) = v.first().copied() {
                    self.gps_power_mode = m.min(2);
                    self.gps_on = self.gps_power_mode != 0;
                }
            }
            tag::WIFI_ON => set_bool(&mut self.wifi_on, v),
            tag::BT_ON => set_bool(&mut self.bt_on, v),
            tag::DND_ON => set_bool(&mut self.dnd_on, v),
            tag::BATTERY_SAVER => set_bool(&mut self.battery_saver, v),
            tag::BRIGHTNESS => {
                if let Some(b) = one_byte(v) {
                    self.brightness = b.clamp(BRIGHTNESS_MIN, BRIGHTNESS_MAX);
                }
            }
            tag::KB_BACKLIGHT => {
                if let Some(mode) = one_byte(v).and_then(kb_from_u8) {
                    self.kb_backlight = mode;
                }
            }
            tag::SCREEN_TIMEOUT => {
                if let Some(b) = one_byte(v) {
                    if b <= SCREEN_TIMEOUT_MAX_IDX {
                        self.screen_timeout_idx = b;
                    }
                }
            }
            tag::LOCK_WHEN_OFF => set_bool(&mut self.lock_when_screen_off, v),
            tag::SAVE_TO_SD => set_bool(&mut self.save_to_sd, v),
            tag::SPEAKER_VOLUME => {
                if let Some(b) = one_byte(v) {
                    self.speaker_volume = b.min(100);
                }
            }
            tag::SOUND_DM => set_bool(&mut self.sound_dm, v),
            tag::SOUND_MENTION => set_bool(&mut self.sound_mention, v),
            tag::KB_KEY_CLICK => set_bool(&mut self.kb_key_click, v),
            tag::AUDIO_CHIME => set_bool(&mut self.audio_chime, v),
            tag::DISTANCE_MILES => set_bool(&mut self.distance_miles, v),
            tag::TEMP_FAHRENHEIT => set_bool(&mut self.temp_fahrenheit, v),
            tag::LANGUAGE => set_str(&mut self.language, v, MAX_LANGUAGE),
            tag::TIMEZONE => set_str(&mut self.timezone, v, MAX_TIMEZONE),
            tag::THEME_ACCENT => set_str(&mut self.theme_accent, v, MAX_ACCENT),
            tag::KEEP_CHAT_HISTORY => set_str(&mut self.keep_chat_history, v, MAX_HISTORY),
            tag::BATTERY_FULL_MV => {
                if v.len() == 4 {
                    let mv = u32::from_le_bytes([v[0], v[1], v[2], v[3]]);
                    // Out-of-range values are dropped to 0 (uncalibrated), never kept.
                    self.battery_full_mv = if crate::battery::is_valid_full_mv(mv) { mv } else { 0 };
                }
            }
            tag::PINNED_APPS => {
                if let Ok(csv) = core::str::from_utf8(v) {
                    self.pinned_apps = csv
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .take(8)
                        .map(String::from)
                        .collect();
                }
            }
            tag::TEXT_SIZE => set_str(&mut self.text_size, v, MAX_SHORT_LABEL),
            tag::LIGHT_MODE => set_bool(&mut self.light_mode, v),
            tag::HIGH_CONTRAST => set_bool(&mut self.high_contrast, v),
            tag::ACCENT_NAME => set_str(&mut self.accent_name, v, MAX_ACCENT),
            tag::BG_MODE => set_str(&mut self.bg_mode, v, MAX_SHORT_LABEL),
            tag::BG_IMAGE_NAME => set_str(&mut self.bg_image_name, v, MAX_SHORT_LABEL),
            tag::CARD_GRADIENT => set_bool(&mut self.card_gradient, v),
            tag::COLOR_CHAT_BUBBLES => set_bool(&mut self.color_chat_bubbles, v),
            tag::COMPACT_MESSAGES => set_bool(&mut self.compact_messages, v),
            tag::ADVERT_ON_BOOT => set_bool(&mut self.advert_on_boot, v),
            tag::ADVERT_FLOOD_INTERVAL => set_str(&mut self.advert_flood_interval, v, MAX_SHORT_LABEL),
            tag::ADVERT_ZERO_HOP_INTERVAL => set_str(&mut self.advert_zero_hop_interval, v, MAX_SHORT_LABEL),
            tag::SHOW_RF_CARD => set_bool(&mut self.show_rf_card, v),
            tag::SHOW_NODES_CARD => set_bool(&mut self.show_nodes_card, v),
            tag::SHOW_CHANNELS_CARD => set_bool(&mut self.show_channels_card, v),
            tag::SHOW_DMS_CARD => set_bool(&mut self.show_dms_card, v),
            tag::SHOW_MENTIONS_CARD => set_bool(&mut self.show_mentions_card, v),
            tag::TRACKBALL_SCROLL_SPEED => {
                if let Some(b) = one_byte(v) {
                    if (1..=5).contains(&b) {
                        self.trackball_scroll_speed = b;
                    }
                }
            }
            tag::LORA_PRESET => set_str(&mut self.lora_preset, v, MAX_TIMEZONE),
            tag::FREQ_MHZ => set_str(&mut self.freq_mhz, v, MAX_HISTORY),
            tag::BW_KHZ => set_str(&mut self.bw_khz, v, MAX_HISTORY),
            tag::SF_VAL => set_str(&mut self.sf_val, v, MAX_HISTORY),
            tag::CR_VAL => set_str(&mut self.cr_val, v, MAX_HISTORY),
            tag::TX_DBM_STR => set_str(&mut self.tx_dbm_str, v, MAX_HISTORY),
            tag::LORA_PRESET_LOCKED => set_bool(&mut self.lora_preset_locked, v),
            tag::PATH_HASH_BYTES => {
                if let Some(b) = one_byte(v) {
                    if (1..=3).contains(&b) {
                        self.path_hash_bytes = b;
                    }
                }
            }
            tag::MUTED_CONVS_CSV => set_str(&mut self.muted_convs_csv, v, MAX_PINNED_CSV),
            tag::MUTED_MENTIONS_CSV => set_str(&mut self.muted_mentions_csv, v, MAX_PINNED_CSV),
            tag::BLOCKED_SENDERS_CSV => set_str(&mut self.blocked_senders_csv, v, MAX_BLOCKED_CSV),
            tag::HIDE_DEVICE_NAME => set_bool(&mut self.hide_device_name, v),
            tag::BG_SOLID_ARGB => set_u32(&mut self.bg_solid_argb, v),
            tag::BG_GRAD_START_ARGB => set_u32(&mut self.bg_grad_start_argb, v),
            tag::BG_GRAD_END_ARGB => set_u32(&mut self.bg_grad_end_argb, v),
            tag::CARD_TINT_ARGB => set_u32(&mut self.card_tint_argb, v),
            tag::WIFI_SSID => set_str(&mut self.wifi_ssid, v, MAX_WIFI_SSID),
            tag::WIFI_PASSPHRASE => set_str(&mut self.wifi_passphrase, v, MAX_WIFI_PASSPHRASE),
            tag::BT_COMPANION_BLE => set_bool(&mut self.bt_companion_ble, v),
            tag::BT_PIN => set_str(&mut self.bt_pin, v, MAX_BT_PIN),
            tag::THEME_PACK => set_str(&mut self.theme_pack, v, MAX_THEME_PACK),
            tag::THEME_OVERRIDE_MASK => {
                if let Some(b) = one_byte(v) {
                    self.theme_override_mask = b & crate::theme::ov::ALL;
                }
            }
            tag::MAP_NIGHT_MODE => set_bool(&mut self.map_night_mode, v),
            tag::MAP_TOPO => set_bool(&mut self.map_topo, v),
            tag::PIN_LOCK_ENABLED => set_bool(&mut self.pin_lock_enabled, v),
            tag::UNLOCK_PIN_HASH => set_str(&mut self.unlock_pin_hash, v, MAX_PIN_HASH),
            tag::UNLOCK_PIN_LEN => {
                if let Some(b) = one_byte(v) {
                    self.unlock_pin_len = match b {
                        n if (UNLOCK_PIN_MIN_LEN as u8..=UNLOCK_PIN_MAX_LEN as u8).contains(&n) => n,
                        _ => 0,
                    };
                }
            }
            tag::UNLOCK_PIN_SALT => set_str(&mut self.unlock_pin_salt, v, 32),
            tag::UNLOCK_PIN_FAILS => {
                if let Some(b) = one_byte(v) {
                    self.unlock_pin_fails = b;
                }
            }
            tag::UNLOCK_PIN_LOCKOUT_UNTIL => set_u32(&mut self.unlock_pin_lockout_until, v),
            tag::WARD_UPLOAD_URL => set_str(&mut self.ward_upload_url, v, MAX_WARD_UPLOAD_URL),
            tag::WARD_UPLOAD_API_KEY => {
                set_str(&mut self.ward_upload_api_key, v, MAX_WARD_UPLOAD_KEY)
            }
            tag::PUBLIC_CHANNEL_VISIBLE => set_bool(&mut self.public_channel_visible, v),
            tag::SIGNAL_AUTO_DISCOVER => set_bool(&mut self.signal_auto_discover, v),
            tag::SIGNAL_POLL_MINS => {
                if let Some(b) = one_byte(v) {
                    // Only the UI-offered intervals are meaningful; snap anything else to 5.
                    self.signal_poll_mins = match b {
                        1 | 5 | 15 | 30 => b,
                        _ => 5,
                    };
                }
            }
            _ => {} // Unknown tag from a newer image: skip.
        }
    }
}

fn put_header(out: &mut Vec<u8>, t: u8, len: usize) {
    // Values are capped well below 255 bytes, so the length always fits in one byte.
    debug_assert!(len <= 255);
    out.push(t);
    out.push(len as u8);
}

fn put_bool(out: &mut Vec<u8>, t: u8, v: bool) {
    put_header(out, t, 1);
    out.push(u8::from(v));
}

fn put_u8(out: &mut Vec<u8>, t: u8, v: u8) {
    put_header(out, t, 1);
    out.push(v);
}

fn put_u32(out: &mut Vec<u8>, t: u8, v: u32) {
    put_header(out, t, 4);
    out.extend_from_slice(&v.to_le_bytes());
}

fn set_u32(dst: &mut u32, v: &[u8]) {
    if v.len() == 4 {
        *dst = u32::from_le_bytes([v[0], v[1], v[2], v[3]]);
    }
}

fn put_str(out: &mut Vec<u8>, t: u8, v: &str, max: usize) {
    // Truncate on a char boundary so the stored value is always valid UTF-8.
    let mut end = v.len().min(max);
    while !v.is_char_boundary(end) {
        end -= 1;
    }
    put_header(out, t, end);
    out.extend_from_slice(&v.as_bytes()[..end]);
}

fn one_byte(v: &[u8]) -> Option<u8> {
    if v.len() == 1 {
        Some(v[0])
    } else {
        None
    }
}

fn set_bool(field: &mut bool, v: &[u8]) {
    if let Some(b) = one_byte(v) {
        *field = b != 0;
    }
}

fn set_str(field: &mut String, v: &[u8], max: usize) {
    if let Ok(s) = core::str::from_utf8(v) {
        if !s.is_empty() && s.len() <= max {
            *field = String::from(s);
        }
    }
}

fn kb_to_u8(mode: KeyboardBacklightMode) -> u8 {
    match mode {
        KeyboardBacklightMode::Off => 0,
        KeyboardBacklightMode::On => 1,
        KeyboardBacklightMode::Auto => 2,
    }
}

fn kb_from_u8(b: u8) -> Option<KeyboardBacklightMode> {
    match b {
        0 => Some(KeyboardBacklightMode::Off),
        1 => Some(KeyboardBacklightMode::On),
        2 => Some(KeyboardBacklightMode::Auto),
        _ => None,
    }
}

/// Parses Advertise schedule labels into seconds.
///
/// Returns `None` for `"Off"`, empty, or unknown labels (schedule disabled).
pub fn advert_interval_secs(label: &str) -> Option<u64> {
    match label.trim() {
        "1 day" => Some(86_400),
        "2 days" => Some(172_800),
        "3 days" => Some(259_200),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn non_default() -> Settings {
        Settings {
            node_name: String::from("RidgeRunner"),
            use_24h: true,
            wifi_on: true,
            brightness: 9,
            kb_backlight: KeyboardBacklightMode::Off,
            screen_timeout_idx: 4,
            lock_when_screen_off: false,
            save_to_sd: true,
            speaker_volume: 30,
            kb_key_click: true,
            language: String::from("Français"),
            battery_full_mv: 4150,
            wifi_ssid: String::from("CampNet-2.4G"),
            wifi_passphrase: String::from("correct-horse-battery-staple"),
            bt_companion_ble: false,
            bt_pin: String::from("654321"),
            theme_pack: String::from("Solar Amber"),
            signal_auto_discover: true,
            signal_poll_mins: 15,
            map_night_mode: false,
            map_topo: true,
            pin_lock_enabled: true,
            unlock_pin_hash: unlock_pin_hash("246810"),
            unlock_pin_len: 6,
            path_hash_bytes: 2,
            ward_upload_url: String::from("https://map.meshcore.dev/api/wardrive"),
            ward_upload_api_key: String::from("test-key-abc"),
            public_channel_visible: false,
            ..Settings::default()
        }
    }

    #[test]
    fn round_trip_preserves_every_field() {
        let s = non_default();
        assert_eq!(Settings::decode(&s.encode()), Ok(s));
    }

    #[test]
    fn unlock_pin_accepts_letters_symbols_and_numbers_within_bounds() {
        assert!(is_valid_unlock_pin("1234"));
        assert!(is_valid_unlock_pin("aB3!xY9z"));
        assert!(is_valid_unlock_pin("p@ss w0r"));
        assert!(!is_valid_unlock_pin("aB3")); // too short
        assert!(!is_valid_unlock_pin("aB3!xY9zQ")); // too long
        assert!(!is_valid_unlock_pin("")); // empty clears, never valid
        assert!(!is_valid_unlock_pin("    ")); // whitespace-only
        assert!(!is_valid_unlock_pin("ab\tcd")); // control characters
        assert!(!is_valid_unlock_pin("pässw0rd")); // non-ASCII (Q10 emits ASCII)
    }

    #[test]
    fn unlock_pin_hash_is_deterministic_hex_and_pin_sensitive() {
        let h = unlock_pin_hash("123456");
        assert_eq!(h.len(), 64);
        assert!(h.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(h, unlock_pin_hash("123456"));
        assert_ne!(h, unlock_pin_hash("123457"));
        assert_ne!(h, unlock_pin_hash(""));
    }

    #[test]
    fn defaults_round_trip() {
        let s = Settings::default();
        assert_eq!(Settings::decode(&s.encode()), Ok(s));
    }

    #[test]
    fn corrupt_byte_is_rejected_by_crc() {
        let mut bytes = non_default().encode();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x40;
        assert_eq!(Settings::decode(&bytes), Err(SettingsError::BadCrc));
    }

    #[test]
    fn truncated_and_bad_magic_are_rejected() {
        let bytes = Settings::default().encode();
        assert_eq!(Settings::decode(&bytes[..6]), Err(SettingsError::Truncated));
        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert_eq!(Settings::decode(&bad), Err(SettingsError::BadMagic));
    }

    #[test]
    fn newer_version_is_refused() {
        let mut body = Vec::new();
        body.extend_from_slice(&SETTINGS_MAGIC);
        body.push(SETTINGS_VERSION + 1);
        let crc = crc32(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        assert_eq!(
            Settings::decode(&body),
            Err(SettingsError::TooNew(SETTINGS_VERSION + 1))
        );
    }

    /// Builds a record by hand: an unknown future tag plus only one known field.
    /// Decoding must skip the unknown tag and default everything else.
    #[test]
    fn unknown_tags_are_skipped_and_missing_tags_default() {
        let mut body = Vec::new();
        body.extend_from_slice(&SETTINGS_MAGIC);
        body.push(SETTINGS_VERSION);
        body.extend_from_slice(&[0x7F, 3, 1, 2, 3]); // unknown tag 0x7F
        body.extend_from_slice(&[tag::USE_24H, 1, 1]); // known field
        let crc = crc32(&body);
        body.extend_from_slice(&crc.to_le_bytes());

        let s = Settings::decode(&body).expect("valid record");
        assert!(s.use_24h);
        assert_eq!(s.node_name, Settings::default().node_name);
        assert_eq!(s.brightness, Settings::default().brightness);
    }

    #[test]
    fn out_of_range_values_fall_back_per_field() {
        let mut body = Vec::new();
        body.extend_from_slice(&SETTINGS_MAGIC);
        body.push(SETTINGS_VERSION);
        body.extend_from_slice(&[tag::BRIGHTNESS, 1, 99]); // above 16: clamped
        body.extend_from_slice(&[tag::SCREEN_TIMEOUT, 1, 42]); // invalid index: default kept
        body.extend_from_slice(&[tag::KB_BACKLIGHT, 1, 9]); // invalid mode: default kept
        body.extend_from_slice(&[tag::LANGUAGE, 2, 0xFF, 0xFE]); // invalid UTF-8: default kept
        body.extend_from_slice(&[tag::PATH_HASH_BYTES, 1, 9]); // invalid: default kept
        let crc = crc32(&body);
        body.extend_from_slice(&crc.to_le_bytes());

        let s = Settings::decode(&body).expect("valid record");
        assert_eq!(s.brightness, BRIGHTNESS_MAX);
        assert_eq!(s.screen_timeout_idx, Settings::default().screen_timeout_idx);
        assert_eq!(s.kb_backlight, Settings::default().kb_backlight);
        assert_eq!(s.language, Settings::default().language);
        assert_eq!(s.path_hash_bytes, Settings::default().path_hash_bytes);
    }

    #[test]
    fn debouncer_waits_for_a_quiet_period_then_saves_once() {
        let mut d = SettingsDebouncer::new(Settings::default(), 1000);
        let mut edited = Settings::default();
        edited.brightness = 3;
        assert_eq!(d.observe(0, &edited), None);
        // Still changing: each new value restarts the window.
        edited.brightness = 4;
        assert_eq!(d.observe(900, &edited), None);
        assert_eq!(d.observe(1500, &edited), None);
        let due = d.observe(1900, &edited).expect("quiet for 1 s");
        assert_eq!(due.brightness, 4);
        d.on_saved();
        assert_eq!(d.observe(5000, &edited), None);
        assert_eq!(d.saved(), &edited);
    }

    #[test]
    fn debouncer_skips_writes_when_a_change_is_reverted() {
        let base = Settings::default();
        let mut d = SettingsDebouncer::new(base.clone(), 1000);
        let mut edited = base.clone();
        edited.dnd_on = true;
        d.observe(0, &edited);
        edited.dnd_on = false;
        assert_eq!(d.observe(2000, &base), None);
    }

    #[test]
    fn debouncer_retries_after_a_failed_write() {
        let mut d = SettingsDebouncer::new(Settings::default(), 1000);
        let mut edited = Settings::default();
        edited.use_24h = true;
        d.observe(0, &edited);
        assert!(d.observe(1000, &edited).is_some());
        // Caller's write failed: no on_saved(). Retry only after another full delay.
        assert_eq!(d.observe(1500, &edited), None);
        assert!(d.observe(2000, &edited).is_some());
        d.on_saved();
        assert_eq!(d.observe(9000, &edited), None);
    }

    #[test]
    fn long_strings_are_truncated_on_a_char_boundary() {
        let s = Settings {
            node_name: "ééééééééééééééééééééééééééééééééééé".into(), // 2 bytes per char
            ..Settings::default()
        };
        let back = Settings::decode(&s.encode()).expect("valid record");
        assert!(back.node_name.len() <= MAX_NODE_NAME);
        assert!(core::str::from_utf8(back.node_name.as_bytes()).is_ok());
    }

    #[test]
    fn muted_conversations_round_trip_and_csv_helpers() {
        let mut s = Settings::default();
        assert!(!csv_contains_id(&s.muted_convs_csv, 0));
        s.muted_convs_csv = csv_set_id(&s.muted_convs_csv, 0, true);
        s.muted_convs_csv = csv_set_id(&s.muted_convs_csv, 4, true);
        s.muted_mentions_csv = csv_set_id(&s.muted_mentions_csv, 0, true);
        assert!(csv_contains_id(&s.muted_convs_csv, 0));
        assert!(csv_contains_id(&s.muted_convs_csv, 4));
        assert!(!csv_contains_id(&s.muted_convs_csv, 2));

        let back = Settings::decode(&s.encode()).expect("valid record");
        assert_eq!(back.muted_convs_csv, "0,4");
        assert_eq!(back.muted_mentions_csv, "0");

        let unmuted = csv_set_id(&back.muted_convs_csv, 0, false);
        assert_eq!(unmuted, "4");
        assert!(!csv_contains_id(&unmuted, 0));
    }

    #[test]
    fn blocked_senders_csv_round_trip_and_helpers() {
        let mut s = Settings::default();
        s.blocked_senders_csv = blocked_senders_csv_add(&s.blocked_senders_csv, "Alice");
        s.blocked_senders_csv = blocked_senders_csv_add(&s.blocked_senders_csv, "Bob");
        s.blocked_senders_csv = blocked_senders_csv_add(&s.blocked_senders_csv, "Alice"); // dedupe
        assert_eq!(s.blocked_senders_csv, "Alice,Bob");
        let list = blocked_senders_from_csv(&s.blocked_senders_csv);
        assert!(is_blocked_sender(&list, "Alice"));
        assert!(!is_blocked_sender(&list, "Carol"));
        // Display name (emoji stripped) must still match a wire name with emoji.
        assert!(is_blocked_sender(
            &blocked_senders_from_csv("Alice"),
            "Alice\u{1F600}"
        ));
        assert_eq!(sender_block_key("Alice\u{1F600}"), "Alice");

        let back = Settings::decode(&s.encode()).expect("valid record");
        assert_eq!(back.blocked_senders_csv, "Alice,Bob");

        let removed = blocked_senders_csv_remove(&back.blocked_senders_csv, "Alice");
        assert_eq!(removed, "Bob");
        assert!(!is_blocked_sender(&blocked_senders_from_csv(&removed), "Alice"));
    }

    #[test]
    fn battery_full_mv_round_trips_and_rejects_out_of_range() {
        let s = Settings {
            battery_full_mv: 4123,
            ..Settings::default()
        };
        let back = Settings::decode(&s.encode()).expect("valid record");
        assert_eq!(back.battery_full_mv, 4123);

        // A nonsense stored value must load as uncalibrated, not as a bogus 100% point.
        let bad = Settings {
            battery_full_mv: 9999,
            ..Settings::default()
        };
        let back = Settings::decode(&bad.encode()).expect("valid record");
        assert_eq!(back.battery_full_mv, 0);
    }

    #[test]
    fn custom_theme_colors_round_trip() {
        let s = Settings {
            bg_solid_argb: 0xFF1A_2B3C,
            bg_grad_start_argb: 0xFF22_3344,
            bg_grad_end_argb: 0xFF05_0A10,
            card_tint_argb: 0xCC22_1233,
            ..Settings::default()
        };
        let back = Settings::decode(&s.encode()).expect("valid record");
        assert_eq!(back.bg_solid_argb, 0xFF1A_2B3C);
        assert_eq!(back.bg_grad_start_argb, 0xFF22_3344);
        assert_eq!(back.bg_grad_end_argb, 0xFF05_0A10);
        assert_eq!(back.card_tint_argb, 0xCC22_1233);
    }

    /// Re-encodes `s` without the given tags, as a record from older firmware would look.
    fn legacy_record(s: &Settings, drop: &[u8]) -> Vec<u8> {
        let raw = s.encode();
        let body = &raw[..raw.len() - 4];
        let mut out = body[..5].to_vec();
        let mut pos = 5;
        while pos + 2 <= body.len() {
            let len = usize::from(body[pos + 1]);
            if !drop.contains(&body[pos]) {
                out.extend_from_slice(&body[pos..pos + 2 + len]);
            }
            pos += 2 + len;
        }
        let crc = crc32(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    #[test]
    fn theme_override_mask_round_trips() {
        let s = Settings {
            theme_pack: String::from("Nordic Frost"),
            theme_override_mask: crate::theme::ov::ACCENT | crate::theme::ov::CARD_GRADIENT,
            ..Settings::default()
        };
        let back = Settings::decode(&s.encode()).expect("valid record");
        assert_eq!(back.theme_override_mask, s.theme_override_mask);
        assert_eq!(back.theme_pack, "Nordic Frost");
        assert_eq!(back.theme_prefs(), s.theme_prefs());
    }

    #[test]
    fn legacy_preset_migrates_to_builtin_pack() {
        let old = Settings {
            theme_accent: String::from("Emerald Tactical"),
            accent_name: String::from("Emerald"),
            bg_mode: String::from("Gradient"),
            ..Settings::default()
        };
        let back =
            Settings::decode(&legacy_record(&old, &[tag::THEME_PACK, tag::THEME_OVERRIDE_MASK]))
                .expect("valid legacy record");
        assert_eq!(back.theme_pack, "Emerald Night");
        assert_eq!(back.theme_override_mask, 0);
        assert_eq!(back.bg_mode, "Theme");
    }

    #[test]
    fn legacy_custom_look_keeps_edits_as_overrides() {
        let old = Settings {
            theme_accent: String::from("Custom"),
            accent_name: String::from("Coral"),
            card_tint_argb: 0xCC22_1233,
            card_gradient: false,
            bg_mode: String::from("Color"),
            high_contrast: true,
            ..Settings::default()
        };
        let back =
            Settings::decode(&legacy_record(&old, &[tag::THEME_PACK, tag::THEME_OVERRIDE_MASK]))
                .expect("valid legacy record");
        use crate::theme::ov;
        assert_eq!(back.theme_pack, "Cyan Steel");
        assert_eq!(
            back.theme_override_mask,
            ov::ACCENT | ov::CARD_TINT | ov::CARD_GRADIENT
        );
        assert_eq!(back.bg_mode, "Color");
        assert!(back.high_contrast);
    }

    #[test]
    fn legacy_external_pack_and_wallpaper_are_kept() {
        let old = Settings {
            theme_pack: String::from("Solar Amber"),
            bg_mode: String::from("Image"),
            bg_image_name: String::from("ORBIT.PNG"),
            ..Settings::default()
        };
        let back = Settings::decode(&legacy_record(&old, &[tag::THEME_OVERRIDE_MASK]))
            .expect("valid legacy record");
        assert_eq!(back.theme_pack, "Solar Amber");
        assert_eq!(back.bg_mode, "Image");
        assert_eq!(back.bg_image_name, "ORBIT.PNG");
    }

    #[test]
    fn advert_interval_secs_parses_known_labels() {
        assert_eq!(advert_interval_secs("Off"), None);
        assert_eq!(advert_interval_secs(""), None);
        assert_eq!(advert_interval_secs("1 day"), Some(86_400));
        assert_eq!(advert_interval_secs("2 days"), Some(172_800));
        assert_eq!(advert_interval_secs("3 days"), Some(259_200));
        assert_eq!(advert_interval_secs("weekly"), None);
    }

    #[test]
    fn advert_schedule_defaults_are_off() {
        let s = Settings::default();
        assert_eq!(s.advert_flood_interval, "Off");
        assert_eq!(s.advert_zero_hop_interval, "Off");
        assert!(!s.advert_on_boot);
    }
}
