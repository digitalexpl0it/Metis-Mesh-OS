mod backup_file;
mod settings_file;
mod tiles;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use metis_mesh_core::avatar::{accent_rgb, avatar_glyph};
use metis_mesh_core::battery::{compute_stats, graph_path};
use metis_mesh_core::demo::{
    initial_battery_history, initial_contacts, initial_conversations, initial_messages,
    initial_telemetry,
};
use metis_mesh_core::models::{
    ChatMessage, Contact, Conversation, ConversationKind, KeyboardBacklightMode, NodeKind,
};
use metis_mesh_core::parser::{format_coords, parse_message};
use metis_mesh_core::settings::{Settings, SettingsDebouncer};
use metis_mesh_ui::passphrase::{
    self as passphrase_ui, EntrySlot, PendingPassphrase, Purpose, QueueSlot,
};
use metis_mesh_ui::settings_bridge::{apply_settings, read_settings};
use metis_mesh_ui::{
    AdminAclEntry, AdminClaimedNode, AdminNeighbor, AdminRegion, AppShortcut, BleDeviceItem, ContactItem,
    ConversationItem, DiscoveredNode, MapPin, MentionItem, MessageItem, MetisMeshWindow, RxHeardEntry,
    SdEntry, SparkBar, WifiNetworkItem, XferPeer,
};
use std::collections::HashMap;
use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

const LOCAL_NODE_NAME: &str = "Metis";

#[derive(Clone, Copy, PartialEq, Eq)]
enum StorageVolume {
    Flash,
    Sd,
}

struct SimSdNode {
    id: i32,
    volume: StorageVolume,
    parent_id: Option<i32>,
    name: String,
    is_dir: bool,
    size_kb: u64,
}

const FLASH_TOTAL_KB: u64 = 16 * 1024; // 16 MB ESP32-S3 Flash
const SD_TOTAL_KB: u64 = 32 * 1024 * 1024; // 32 GB microSD

fn initial_sd_nodes() -> Vec<SimSdNode> {
    vec![
        // Internal Flash (/flash)
        SimSdNode { id: 101, volume: StorageVolume::Flash, parent_id: None, name: "DATA".into(), is_dir: true, size_kb: 0 },
        SimSdNode { id: 102, volume: StorageVolume::Flash, parent_id: None, name: "BACKUPS".into(), is_dir: true, size_kb: 0 },
        SimSdNode { id: 110, volume: StorageVolume::Flash, parent_id: Some(101), name: "BATTA.LOG".into(), is_dir: false, size_kb: 8 },
        SimSdNode { id: 120, volume: StorageVolume::Flash, parent_id: Some(102), name: "BKP00001.MBK".into(), is_dir: false, size_kb: 1 },
        // microSD (/sd)
        SimSdNode { id: 1, volume: StorageVolume::Sd, parent_id: None, name: "maps".into(), is_dir: true, size_kb: 0 },
        SimSdNode { id: 2, volume: StorageVolume::Sd, parent_id: None, name: "BACKUPS".into(), is_dir: true, size_kb: 0 },
        SimSdNode { id: 3, volume: StorageVolume::Sd, parent_id: None, name: "DATA".into(), is_dir: true, size_kb: 0 },
        SimSdNode { id: 4, volume: StorageVolume::Sd, parent_id: None, name: "wallpapers".into(), is_dir: true, size_kb: 0 },
        SimSdNode { id: 5, volume: StorageVolume::Sd, parent_id: None, name: "cities.bin".into(), is_dir: false, size_kb: 3_840 },
        SimSdNode { id: 10, volume: StorageVolume::Sd, parent_id: Some(1), name: "us-west-z14.pack".into(), is_dir: false, size_kb: 2_621_440 },
        SimSdNode { id: 11, volume: StorageVolume::Sd, parent_id: Some(1), name: "sierra-topo.pack".into(), is_dir: false, size_kb: 1_572_864 },
        SimSdNode { id: 12, volume: StorageVolume::Sd, parent_id: Some(1), name: "bay-area.pmtiles".into(), is_dir: false, size_kb: 418_200 },
        SimSdNode { id: 20, volume: StorageVolume::Sd, parent_id: Some(2), name: "metis-backup.bin".into(), is_dir: false, size_kb: 128 },
        SimSdNode { id: 21, volume: StorageVolume::Sd, parent_id: Some(2), name: "keys-2026-11.bak".into(), is_dir: false, size_kb: 16 },
        SimSdNode { id: 30, volume: StorageVolume::Sd, parent_id: Some(3), name: "contacts.db".into(), is_dir: false, size_kb: 64 },
        SimSdNode { id: 31, volume: StorageVolume::Sd, parent_id: Some(3), name: "messages.log".into(), is_dir: false, size_kb: 512 },
        SimSdNode { id: 32, volume: StorageVolume::Sd, parent_id: Some(3), name: "settings.toml".into(), is_dir: false, size_kb: 8 },
        SimSdNode { id: 40, volume: StorageVolume::Sd, parent_id: Some(4), name: "topo-night.png".into(), is_dir: false, size_kb: 240 },
        SimSdNode { id: 41, volume: StorageVolume::Sd, parent_id: Some(4), name: "alpine-grid.png".into(), is_dir: false, size_kb: 195 },
    ]
}

fn format_size_kb(kb: u64) -> String {
    if kb >= 1024 * 1024 {
        format!("{:.1} GB", kb as f64 / (1024.0 * 1024.0))
    } else if kb >= 1024 {
        format!("{:.1} MB", kb as f64 / 1024.0)
    } else {
        format!("{kb} KB")
    }
}

fn sd_dir_path(nodes: &[SimSdNode], volume: StorageVolume, dir_id: Option<i32>) -> String {
    let root = match volume {
        StorageVolume::Flash => "/flash",
        StorageVolume::Sd => "/sd",
    };
    let mut parts = Vec::new();
    let mut cur = dir_id;
    while let Some(id) = cur {
        if let Some(n) = nodes.iter().find(|n| n.id == id) {
            parts.push(n.name.as_str());
            cur = n.parent_id;
        } else {
            break;
        }
    }
    parts.reverse();
    if parts.is_empty() {
        root.to_string()
    } else {
        format!("{root}/{}", parts.join("/"))
    }
}

fn sync_sd_files(ui: &MetisMeshWindow, state: &SimState) {
    let flash_used_kb: u64 = state
        .sd_nodes
        .iter()
        .filter(|n| n.volume == StorageVolume::Flash && !n.is_dir)
        .map(|n| n.size_kb)
        .sum();
    let flash_free_kb = FLASH_TOTAL_KB.saturating_sub(flash_used_kb);
    let flash_used_pct = ((flash_used_kb * 100) / FLASH_TOTAL_KB).clamp(0, 100) as i32;

    ui.set_flash_used_pct(flash_used_pct);
    ui.set_flash_used_label(SharedString::from(format_size_kb(flash_used_kb)));
    ui.set_flash_free_label(SharedString::from(format_size_kb(flash_free_kb)));
    ui.set_flash_total_label(SharedString::from("16.0 MB Internal Flash"));

    let sd_used_kb: u64 = state
        .sd_nodes
        .iter()
        .filter(|n| n.volume == StorageVolume::Sd && !n.is_dir)
        .map(|n| n.size_kb)
        .sum();
    let sd_free_kb = SD_TOTAL_KB.saturating_sub(sd_used_kb);
    let sd_used_pct = ((sd_used_kb * 100) / SD_TOTAL_KB).clamp(0, 100) as i32;

    ui.set_sd_used_pct(sd_used_pct);
    ui.set_sd_used_label(SharedString::from(format_size_kb(sd_used_kb)));
    ui.set_sd_free_label(SharedString::from(format_size_kb(sd_free_kb)));
    ui.set_sd_total_label(SharedString::from("32.0 GB microSD"));
    ui.set_sd_current_path(SharedString::from(sd_dir_path(
        &state.sd_nodes,
        state.sd_cur_volume,
        state.sd_cur_dir,
    )));

    let mut entries: Vec<SdEntry> = state
        .sd_nodes
        .iter()
        .filter(|n| n.volume == state.sd_cur_volume && n.parent_id == state.sd_cur_dir)
        .map(|n| {
            let item_count = if n.is_dir {
                state.sd_nodes.iter().filter(|c| c.parent_id == Some(n.id)).count() as i32
            } else {
                0
            };
            SdEntry {
                id: n.id,
                name: SharedString::from(n.name.as_str()),
                is_dir: n.is_dir,
                size_label: SharedString::from(format_size_kb(n.size_kb)),
                item_count,
            }
        })
        .collect();
    // Folders first, then alphabetical.
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    ui.set_sd_entries(ModelRc::new(VecModel::from(entries)));
}

struct SimMention {
    id: i32,
    conversation_id: i32,
    channel_name: String,
    sender_name: String,
    sender_node_id: u32,
    body: String,
    timestamp: String,
    age_days: i32,
}

fn initial_mentions() -> Vec<SimMention> {
    vec![
        SimMention {
            id: 1,
            conversation_id: 1,
            channel_name: "#Public".into(),
            sender_name: "🌲 PineRidge".into(),
            sender_node_id: 101,
            body: "@Metis signal is +9dB here! Drop pin 38.7521, -121.2880".into(),
            timestamp: "11:14 AM".into(),
            age_days: 0,
        },
        SimMention {
            id: 2,
            conversation_id: 2,
            channel_name: "#TrailOps".into(),
            sender_name: "🧭 SierraBase".into(),
            sender_node_id: 102,
            body: "@Metis check-in confirmed on Summit repeater".into(),
            timestamp: "2d ago".into(),
            age_days: 2,
        },
        SimMention {
            id: 3,
            conversation_id: 1,
            channel_name: "#Public".into(),
            sender_name: "⛰️ TahoeRelay".into(),
            sender_node_id: 103,
            body: "@Metis new US-West preset pushed for weekend net".into(),
            timestamp: "9d ago".into(),
            age_days: 9,
        },
        SimMention {
            id: 4,
            conversation_id: 2,
            channel_name: "#TrailOps".into(),
            sender_name: "📡 FolsomRpt".into(),
            sender_node_id: 104,
            body: "@Metis battery telemetry looking solid at 4.12V".into(),
            timestamp: "34d ago".into(),
            age_days: 34,
        },
    ]
}

fn sync_mentions(ui: &MetisMeshWindow, state: &SimState) {
    let items: Vec<MentionItem> = state
        .mentions
        .iter()
        .map(|m| MentionItem {
            id: m.id,
            conversation_id: m.conversation_id,
            channel_name: SharedString::from(m.channel_name.as_str()),
            sender_name: SharedString::from(m.sender_name.as_str()),
            avatar: SharedString::from(avatar_glyph(&m.sender_name)),
            accent: rgb_to_color(accent_rgb(m.sender_node_id)),
            body: SharedString::from(m.body.as_str()),
            timestamp: SharedString::from(m.timestamp.as_str()),
            age_days: m.age_days,
        })
        .collect();
    ui.set_mentions_list(ModelRc::new(VecModel::from(items)));
}

#[derive(Clone)]
struct SimDiscoveredNode {
    id: i32,
    name: String,
    node_id: u32,
    rssi_dbm: i32,
    distance: String,
    route: String,
    seen_secs: i32,
}

fn initial_discovered_nodes() -> Vec<SimDiscoveredNode> {
    vec![
        SimDiscoveredNode { id: 1, name: "🌲 PineRidge".into(), node_id: 101, rssi_dbm: -55, distance: "0.4 mi".into(), route: "Direct".into(), seen_secs: 1 },
        SimDiscoveredNode { id: 2, name: "📡 FolsomRpt".into(), node_id: 104, rssi_dbm: -68, distance: "1.6 mi".into(), route: "Direct".into(), seen_secs: 3 },
        SimDiscoveredNode { id: 3, name: "🧭 SierraBase".into(), node_id: 102, rssi_dbm: -81, distance: "3.2 mi".into(), route: "1 hop".into(), seen_secs: 4 },
        SimDiscoveredNode { id: 4, name: "⛰️ TahoeRelay".into(), node_id: 103, rssi_dbm: -94, distance: "7.8 mi".into(), route: "1 hop".into(), seen_secs: 6 },
        SimDiscoveredNode { id: 5, name: "🛰️ RosevilleNet".into(), node_id: 105, rssi_dbm: -72, distance: "2.1 mi".into(), route: "Direct".into(), seen_secs: 2 },
    ]
}

fn sync_discovered_nodes(ui: &MetisMeshWindow, state: &SimState) {
    let mut items: Vec<DiscoveredNode> = state
        .discovered_nodes
        .iter()
        .map(|n| DiscoveredNode {
            id: n.id,
            name: SharedString::from(n.name.as_str()),
            avatar: SharedString::from(avatar_glyph(&n.name)),
            accent: rgb_to_color(accent_rgb(n.node_id)),
            rssi_dbm: n.rssi_dbm,
            distance: SharedString::from(n.distance.as_str()),
            route: SharedString::from(n.route.as_str()),
            role: SharedString::from(if n.name.contains("Rpt") || n.name.contains("Relay") || n.name.contains("Net") { "Repeater" } else { "Companion" }),
            seen_secs: n.seen_secs,
            saved: state.contacts.iter().any(|c| c.name == n.name),
            favorite: state.contacts.iter().any(|c| c.name == n.name && c.favorite),
            claimed: state.contacts.iter().any(|c| c.name == n.name && contact_claimed(state, c.node_id as i32)),
            pubkey_short: SharedString::from(format!("{:08X}", n.node_id)),
        })
        .collect();
    // Strongest signal first
    items.sort_by(|a, b| b.rssi_dbm.cmp(&a.rssi_dbm));
    ui.set_discovered_nodes(ModelRc::new(VecModel::from(items)));
    ui.set_discover_scanning(state.discover_countdown > 0);
    ui.set_discover_refresh_secs(state.discover_countdown);
}

struct SimState {
    conversations: Vec<Conversation>,
    messages: Vec<ChatMessage>,
    contacts: Vec<Contact>,
    /// node_id -> admin password for claimed repeaters (sim-only; firmware uses flash_kv).
    claimed_passwords: HashMap<i32, String>,
    device_info_node: Option<i32>,
    admin_target: Option<i32>,
    admin_logged_in: bool,
    admin_is_admin: bool,
    admin_section: i32,
    /// Stateful fake repeaters keyed by node id (sim Admin backend).
    repeaters: HashMap<i32, FakeRepeater>,
    mentions: Vec<SimMention>,
    discovered_nodes: Vec<SimDiscoveredNode>,
    discover_countdown: i32,
    sd_nodes: Vec<SimSdNode>,
    sd_cur_volume: StorageVolume,
    sd_cur_dir: Option<i32>,
    pinned_ids: Vec<String>,
    open_conv_id: i32,
    kb_mode: KeyboardBacklightMode,
    contact_cat_filter: i32,
    contact_sort: i32,
    contact_search: String,
    use_24h: bool,
    blocked_users: Vec<String>,
    map_lat: f64,
    map_lon: f64,
    next_msg_id: u32,
    tick: u32,
}

const MAX_PINNED_APPS: usize = 8;
/// Plot box for the Battery Stats graph; must match the Path geometry in settings_view.slint.
const BATTERY_GRAPH_W: f32 = 244.0;
const BATTERY_GRAPH_H: f32 = 72.0;

fn rgb_to_color(rgb: u32) -> Color {
    Color::from_rgb_u8(
        ((rgb >> 16) & 0xFF) as u8,
        ((rgb >> 8) & 0xFF) as u8,
        (rgb & 0xFF) as u8,
    )
}

/// Formats a list timestamp ("HH:MM") as 12h AM/PM or 24h; passes through labels like "Yesterday" or "Now".
fn format_list_timestamp(raw: &str, use_24h: bool) -> String {
    let mut parts = raw.split(':');
    if let (Some(h_str), Some(m_str)) = (parts.next(), parts.next()) {
        if let (Ok(h), Ok(m)) = (h_str.trim().parse::<u32>(), m_str.trim().parse::<u32>()) {
            if use_24h {
                return format!("{:02}:{:02}", h % 24, m % 60);
            } else {
                let (h12, suffix) = match h % 24 {
                    0 => (12, "AM"),
                    1..=11 => (h % 24, "AM"),
                    12 => (12, "PM"),
                    _ => ((h % 24) - 12, "PM"),
                };
                return format!("{}:{:02} {}", h12, m % 60, suffix);
            }
        }
    }
    raw.to_string()
}

fn to_conv_item(c: &Conversation, use_24h: bool) -> ConversationItem {
    let is_private = c.kind == ConversationKind::Channel && c.region_scope == "Private";
    // Sim stand-in key (the desktop sim has no real PSK store): derived from the
    // title so picker shares and invite chips stay self-consistent in the simulator.
    let secret = if is_private {
        metis_mesh_core::meshcore::ChannelSecret::from_hashtag(&format!(
            "sim-channel-key:{}",
            c.title
        ))
        .to_hex()
    } else {
        String::new()
    };
    ConversationItem {
        id: c.id as i32,
        node_id: c.node_id as i32,
        title: SharedString::from(c.title.as_str()),
        avatar: SharedString::from(avatar_glyph(&c.title)),
        accent: rgb_to_color(accent_rgb(c.node_id)),
        is_dm: c.kind == ConversationKind::Dm,
        is_private,
        secret: SharedString::from(secret.as_str()),
        region_scope: SharedString::from(c.region_scope.as_str()),
        preview: SharedString::from(c.last_preview.as_str()),
        time: SharedString::from(format_list_timestamp(&c.last_time, use_24h)),
        unread: c.unread as i32,
        has_mention: c.has_mention,
    }
}

/// Formats a message timestamp ("HH:MM") with date and 12h AM/PM or 24h time
/// based on the user's clock format setting.
fn format_bubble_timestamp(raw: &str, use_24h: bool) -> String {
    let mut parts = raw.split(':');
    if let (Some(h_str), Some(m_str)) = (parts.next(), parts.next()) {
        if let (Ok(h), Ok(m)) = (h_str.trim().parse::<u32>(), m_str.trim().parse::<u32>()) {
            if use_24h {
                return format!("Nov 24, 2026 {:02}:{:02}", h % 24, m % 60);
            } else {
                let (h12, suffix) = match h % 24 {
                    0 => (12, "AM"),
                    1..=11 => (h % 24, "AM"),
                    12 => (12, "PM"),
                    _ => ((h % 24) - 12, "PM"),
                };
                return format!("Nov 24, 2026 {}:{:02} {}", h12, m % 60, suffix);
            }
        }
    }
    format!("Nov 24, 2026 {}", raw)
}

/// Built-in emoji artwork keyed by emoji lookup key (Unicode scalar / flag-pair key),
/// mirroring the firmware `EmojiRegistry`. On hardware the full Twemoji set comes from
/// `emoji.pack` decoded into PSRAM; the sim resolves the same built-ins so received
/// chats show the same artwork (everything else degrades like the firmware).
fn builtin_emoji_icons(ui: &MetisMeshWindow) -> HashMap<u32, slint::Image> {
    let model = ui.get_builtin_emojis();
    let mut icons = HashMap::new();
    for i in 0..model.row_count() {
        if let Some(entry) = model.row_data(i) {
            if let Some(key) = metis_mesh_core::emoji_pack::lead_key_for_str(entry.ch.as_str()) {
                icons.insert(key, entry.icon);
            }
        }
    }
    icons
}

fn to_msg_item(
    m: &ChatMessage,
    saved_contacts: &[Contact],
    use_24h: bool,
    emoji_icons: &HashMap<u32, slint::Image>,
    member_channel_titles: &[String],
) -> MessageItem {
    let parsed = parse_message(&m.body, LOCAL_NODE_NAME);
    let contact_share = parsed.shared_contact_name.unwrap_or_default();
    let contact_saved = !contact_share.is_empty()
        && saved_contacts
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(&contact_share));
    let (gps_label, gps_lat, gps_lon) = match parsed.gps_coords {
        Some((lat, lon)) => (format_coords(lat, lon), lat as f32, lon as f32),
        None => (String::new(), 0.0, 0.0),
    };

    let heard_count = if m.outgoing {
        6 + ((m.id % 5) as i32)
    } else {
        0
    };
    let rssi = -82 - ((m.id % 28) as i32);
    let snr_val = 9.5 - ((m.id % 14) as f32) * 1.2;
    let snr = if snr_val >= 0.0 {
        format!("+{snr_val:.1} dB")
    } else {
        format!("{snr_val:.1} dB")
    };

    // Strip raw `@[Name]` or `@Name` from the displayed body when shown as a pill,
    // and track whether it appeared before the message text or after it.
    let (display_body, mention_before_body) = if let Some(ref pill) = parsed.mention_pill {
        let trimmed_body = m.body.trim_start();
        let name = pill.trim_start_matches('@');
        let bracketed = format!("@[{name}]");
        let before = trimmed_body.starts_with(&bracketed) || trimmed_body.starts_with(pill.as_str());
        let stripped = if m.body.contains(&bracketed) {
            m.body.replacen(&bracketed, "", 1)
        } else if m.body.contains(pill.as_str()) {
            m.body.replacen(pill.as_str(), "", 1)
        } else {
            m.body.clone()
        };
        (stripped.trim().to_string(), before)
    } else {
        (m.body.clone(), false)
    };

    let split = metis_mesh_core::emoji::split_emoji_keys(&display_body);
    let mut emoji_items: Vec<slint::Image> = Vec::new();
    let mut missing_artwork = 0usize;
    for key in &split.keys {
        match emoji_icons.get(key) {
            Some(icon) => emoji_items.push(icon.clone()),
            None => missing_artwork += 1,
        }
    }
    // Emoji-only message whose artwork is unavailable (the full set needs `emoji.pack`):
    // show an honest placeholder instead of an empty bubble, matching the firmware.
    let body_text = if split.text.is_empty() && emoji_items.is_empty() && missing_artwork > 0 {
        "[emoji]".to_string()
    } else {
        split.text.clone()
    };

    let sender_split = metis_mesh_core::emoji::split_emoji_keys(&m.sender_name);
    let sender_emoji_items: Vec<slint::Image> = sender_split
        .keys
        .iter()
        .filter_map(|key| emoji_icons.get(key).cloned())
        .collect();

    let channel_share = parsed.shared_channel_name.clone().unwrap_or_default();
    let channel_share_secret = parsed.shared_channel_secret.clone().unwrap_or_default();
    let channel_joined = !channel_share.is_empty()
        && member_channel_titles.iter().any(|t| {
            t.trim_start_matches('#')
                .eq_ignore_ascii_case(channel_share.trim_start_matches('#'))
        });
    MessageItem {
        id: m.id as i32,
        sender_name: SharedString::from(sender_split.text.as_str()),
        avatar: SharedString::from(avatar_glyph(&m.sender_name)),
        accent: rgb_to_color(accent_rgb(m.sender_node_id)),
        body: SharedString::from(body_text.as_str()),
        emoji_images: ModelRc::new(VecModel::from(emoji_items)),
        sender_emoji_images: ModelRc::new(VecModel::from(sender_emoji_items)),
        timestamp: SharedString::from(format_bubble_timestamp(&m.timestamp, use_24h)),
        status: SharedString::from(m.status.as_str()),
        hops: m.hops as i32,
        heard_count,
        byte_len: m.body.len() as i32,
        rssi,
        snr: SharedString::from(snr),
        outgoing: m.outgoing,
        has_self_mention: parsed.has_self_mention,
        mention_pill: SharedString::from(parsed.mention_pill.unwrap_or_default()),
        mention_before_body,
        channel_tag: SharedString::from(parsed.channel_tag.unwrap_or_default()),
        contact_share: SharedString::from(contact_share),
        contact_saved,
        channel_share: SharedString::from(channel_share.as_str()),
        channel_share_secret: SharedString::from(channel_share_secret.as_str()),
        channel_joined,
        gps_label: SharedString::from(gps_label),
        gps_lat,
        gps_lon,
        reaction: SharedString::from(m.reaction.as_str()),
    }
}

fn to_contact_item(c: &Contact, claimed: bool) -> ContactItem {
    let kind_index = match c.kind {
        NodeKind::Companion => 0,
        NodeKind::Repeater => 1,
        NodeKind::Room => 2,
    };
    ContactItem {
        node_id: c.node_id as i32,
        name: SharedString::from(c.name.as_str()),
        avatar: SharedString::from(avatar_glyph(&c.name)),
        accent: rgb_to_color(accent_rgb(c.node_id)),
        kind_label: SharedString::from(c.kind.label()),
        kind_index,
        favorite: c.favorite,
        saved: c.saved,
        claimed,
        rssi: c.rssi_dbm as i32,
        snr: SharedString::from(format!("{:+.1}dB", c.snr_db)),
        hops: c.hops as i32,
        last_heard: SharedString::from(c.last_heard.as_str()),
        has_gps: c.lat.is_some() && c.lon.is_some(),
        lat: c.lat.unwrap_or(0.0) as f32,
        lon: c.lon.unwrap_or(0.0) as f32,
    }
}

fn contact_claimed(st: &SimState, node_id: i32) -> bool {
    st.claimed_passwords.contains_key(&node_id)
}

/// Simulated Transfer receivers shown on the Send screen.
fn sim_xfer_peers() -> ModelRc<XferPeer> {
    ModelRc::new(VecModel::from(vec![
        XferPeer { name: SharedString::from("T-Deck-Bravo"), rssi: -52 },
        XferPeer { name: SharedString::from("Cabin-TDeck"), rssi: -68 },
    ]))
}


fn sync_admin_claimed(ui: &MetisMeshWindow, st: &SimState) {
    let rows: Vec<AdminClaimedNode> = st
        .contacts
        .iter()
        .filter(|c| st.claimed_passwords.contains_key(&(c.node_id as i32)))
        .map(|c| AdminClaimedNode {
            node_id: c.node_id as i32,
            name: SharedString::from(c.name.as_str()),
            pubkey_short: SharedString::from(format!("{:08X}", c.node_id)),
            role_label: SharedString::from(c.kind.label()),
        })
        .collect();
    ui.set_admin_claimed_nodes(ModelRc::new(VecModel::from(rows)));
}

/// One simulated MeshCore repeater behind the Admin app. Refresh reads this
/// state; Apply/CLI mutations write it, so the sim behaves like real hardware.
#[derive(Clone)]
struct FakeNeighbor {
    name: String,
    prefix: String,
    detail: String,
}

#[derive(Clone)]
struct FakeAcl {
    name: String,
    key: String,
    perm: i32,
}

#[derive(Clone)]
struct FakeRepeater {
    name: String,
    owner: String,
    lat: f32,
    lon: f32,
    freq: String,
    bw: String,
    sf: String,
    cr: String,
    tx: String,
    repeat: bool,
    path_hash_mode: i32,
    admin_password: String,
    guest_password: String,
    regions: Vec<(String, String)>,
    home_region: String,
    neighbors: Vec<FakeNeighbor>,
    acl: Vec<FakeAcl>,
    clock: String,
    version: String,
    flood_interval: String,
    zero_interval: String,
}

impl FakeRepeater {
    fn seeded(node_id: i32, name: &str, admin_password: &str) -> Self {
        let alt = node_id % 2 == 0;
        Self {
            name: if name.is_empty() { format!("Rpt-{node_id:04X}") } else { name.to_string() },
            owner: if alt { "K6DR|Folsom CA".into() } else { "N0CALL".into() },
            lat: if alt { 38.6789 } else { 37.7749 },
            lon: if alt { -121.176 } else { -122.4194 },
            freq: if alt { "910.525".into() } else { "915.800".into() },
            bw: "62.5".into(),
            sf: "7".into(),
            cr: "5".into(),
            tx: "22".into(),
            repeat: true,
            path_hash_mode: 2,
            admin_password: admin_password.to_string(),
            guest_password: String::new(),
            regions: vec![
                ("*".into(), "F".into()),
                ("us".into(), "F".into()),
                ("us.ca".into(), "home F".into()),
            ],
            home_region: "us.ca".into(),
            neighbors: vec![
                FakeNeighbor { name: "PineRidge".into(), prefix: "A1B2C3D4E5F60708".into(), detail: "2m ago · SNR 9.0 dB".into() },
                FakeNeighbor { name: "FolsomRpt".into(), prefix: "AD412ECC00112233".into(), detail: "8m ago · SNR 4.2 dB".into() },
            ],
            acl: vec![
                FakeAcl { name: "Metis (you)".into(), key: "AA11BB22CC33DD44EE55FF6600112233445566778899AABBCCDDEEFF00112233".into(), perm: 3 },
                FakeAcl { name: "Guest-01".into(), key: "BB22CC33DD44EE55FF6600112233445566778899AABBCCDDEEFF0011223344AA".into(), perm: 1 },
            ],
            clock: "2026-12-02 08:15:00".into(),
            version: "v1.14.0 (sim)".into(),
            flood_interval: "8".into(),
            zero_interval: "120".into(),
        }
    }
}

/// Returns the fake repeater for `node_id`, seeding it from the contact on first use.
fn fake_repeater(st: &mut SimState, node_id: i32) -> &mut FakeRepeater {
    if !st.repeaters.contains_key(&node_id) {
        let name = st
            .contacts
            .iter()
            .find(|c| c.node_id as i32 == node_id)
            .map(|c| c.name.clone())
            .unwrap_or_default();
        let pw = st.claimed_passwords.get(&node_id).cloned().unwrap_or_default();
        st.repeaters.insert(node_id, FakeRepeater::seeded(node_id, &name, &pw));
    }
    st.repeaters.get_mut(&node_id).unwrap()
}

const ACL_PERM_LABELS: [&str; 4] = ["guest", "read-only", "read-write", "admin"];

/// Renders one Admin section from fake-repeater state (the sim "Refresh").
fn sim_render_section(ui: &MetisMeshWindow, st: &mut SimState, section: i32) {
    let Some(id) = st.admin_target else { return };
    // Pull contact name into the fake on Device refresh (mirrors outcome persistence).
    let fake = fake_repeater(st, id).clone();
    match section {
        3 => {
            ui.set_admin_status_text(SharedString::from(
                format!(
                    "Batt 4120 mV\nUptime 12h 4m\nRX 1842 / TX 391\nAirtime TX 18s RX 142s\nLast RSSI -91 / SNR +6.5\nTX queue 2\nClock: {}\n{}",
                    fake.clock, fake.version
                )
                .as_str(),
            ));
            ui.set_admin_maint_text(SharedString::from(
                format!("Clock: {}\nVersion: {}", fake.clock, fake.version).as_str(),
            ));
            ui.set_admin_fw_version(SharedString::from(fake.version.as_str()));
        }
        4 => {
            ui.set_admin_neighbors(ModelRc::new(VecModel::from(
                fake.neighbors
                    .iter()
                    .map(|n| AdminNeighbor {
                        name: SharedString::from(n.name.as_str()),
                        detail: SharedString::from(n.detail.as_str()),
                        pubkey_prefix: SharedString::from(n.prefix.as_str()),
                    })
                    .collect::<Vec<_>>(),
            )));
        }
        5 => {
            ui.set_admin_acl_entries(ModelRc::new(VecModel::from(
                fake.acl
                    .iter()
                    .map(|a| AdminAclEntry {
                        name: SharedString::from(a.name.as_str()),
                        perm_label: SharedString::from(ACL_PERM_LABELS[a.perm.clamp(0, 3) as usize]),
                        can_revoke: st.admin_is_admin,
                        revoke_cmd: SharedString::from(format!("setperm {} 0", a.key).as_str()),
                    })
                    .collect::<Vec<_>>(),
            )));
        }
        6 => {
            ui.set_admin_radio_freq_draft(SharedString::from(fake.freq.as_str()));
            ui.set_admin_radio_bw_draft(SharedString::from(fake.bw.as_str()));
            ui.set_admin_radio_sf_draft(SharedString::from(fake.sf.as_str()));
            ui.set_admin_radio_cr_draft(SharedString::from(fake.cr.as_str()));
            ui.set_admin_radio_tx_draft(SharedString::from(fake.tx.as_str()));
            ui.set_admin_radio_repeat_on(fake.repeat);
            ui.set_admin_radio_text(SharedString::from(
                format!(
                    "{} MHz · {} kHz · SF{} · CR{} · TX {} dBm · repeat {}",
                    fake.freq,
                    fake.bw,
                    fake.sf,
                    fake.cr,
                    fake.tx,
                    if fake.repeat { "on" } else { "off" }
                )
                .as_str(),
            ));
        }
        8 => {
            ui.set_admin_target_name(SharedString::from(fake.name.as_str()));
            ui.set_admin_name_draft(SharedString::from(fake.name.as_str()));
            ui.set_admin_owner_draft(SharedString::from(fake.owner.as_str()));
            ui.set_admin_device_text(SharedString::from(
                format!(
                    "Name: {}\nOwner: {}\nRole: Repeater\nHops: Direct\nLast advert: 12s ago\nPosition: {:.5},{:.5}\nPubkey: {:08X}…",
                    fake.name, fake.owner, fake.lat, fake.lon, id
                )
                .as_str(),
            ));
            // Learned name replaces Node-XXXX in contacts, like firmware outcomes.
            if let Some(c) = st.contacts.iter_mut().find(|c| c.node_id as i32 == id) {
                c.name = fake.name.clone();
            }
        }
        9 => {
            ui.set_admin_path_hash_mode(fake.path_hash_mode);
            ui.set_admin_path_text(SharedString::from(
                format!(
                    "Route: Direct (0 hop)\npath.hash.mode → {} ({}-byte advert hashes)",
                    fake.path_hash_mode,
                    fake.path_hash_mode + 1
                )
                .as_str(),
            ));
            ui.set_admin_region_home(SharedString::from(fake.home_region.as_str()));
            ui.set_admin_regions(ModelRc::new(VecModel::from(
                fake.regions
                    .iter()
                    .map(|(n, d)| AdminRegion {
                        name: SharedString::from(n.as_str()),
                        detail: SharedString::from(d.as_str()),
                    })
                    .collect::<Vec<_>>(),
            )));
            ui.set_admin_region_text(SharedString::from(
                fake.regions
                    .iter()
                    .map(|(n, d)| format!("{n} {d}"))
                    .collect::<Vec<_>>()
                    .join("\n")
                    .as_str(),
            ));
        }
        10 => {
            ui.set_admin_lat_draft(SharedString::from(format!("{:.5}", fake.lat).as_str()));
            ui.set_admin_lon_draft(SharedString::from(format!("{:.5}", fake.lon).as_str()));
        }
        11 => {
            ui.set_admin_guest_password_draft(SharedString::from(fake.guest_password.as_str()));
        }
        12 => {
            ui.set_admin_maint_text(SharedString::from(
                format!("Clock: {}\nVersion: {}", fake.clock, fake.version).as_str(),
            ));
            ui.set_admin_fw_version(SharedString::from(fake.version.as_str()));
            ui.set_admin_flood_interval_draft(SharedString::from(fake.flood_interval.as_str()));
            ui.set_admin_zero_interval_draft(SharedString::from(fake.zero_interval.as_str()));
        }
        _ => {}
    }
}

fn fill_device_info_sim(ui: &MetisMeshWindow, st: &SimState, node_id: i32, from_discover: bool) -> bool {
    if let Some(c) = st.contacts.iter().find(|c| c.node_id as i32 == node_id) {
        ui.set_device_info_name(SharedString::from(c.name.as_str()));
        ui.set_device_info_role(SharedString::from(c.kind.label()));
        ui.set_device_info_pubkey_short(SharedString::from(format!("{:08X}", c.node_id)));
        ui.set_device_info_pubkey_full(SharedString::from(format!("sim-node-{:08x}", c.node_id)));
        ui.set_device_info_rssi(c.rssi_dbm as i32);
        ui.set_device_info_snr(SharedString::from(format!("{:+.1}dB", c.snr_db)));
        ui.set_device_info_route(SharedString::from(if c.hops == 0 { "Direct" } else { "Multi-hop" }));
        ui.set_device_info_last_seen(SharedString::from(c.last_heard.as_str()));
        let loc = match (c.lat, c.lon) {
            (Some(la), Some(lo)) => format!("{la:.4}, {lo:.4}"),
            _ => String::new(),
        };
        ui.set_device_info_location(SharedString::from(loc));
        ui.set_device_info_claimed(contact_claimed(st, node_id));
        ui.set_device_info_favorite(c.favorite);
        ui.set_device_info_saved(c.saved);
        ui.set_device_info_avatar(SharedString::from(avatar_glyph(&c.name)));
        ui.set_device_info_accent(rgb_to_color(accent_rgb(c.node_id)));
        ui.set_device_info_from_discover(from_discover);
        return true;
    }
    if let Some(n) = st.discovered_nodes.iter().find(|n| n.id == node_id || n.node_id as i32 == node_id) {
        let role = if n.name.contains("Rpt") || n.name.contains("Relay") || n.name.contains("Net") {
            "Repeater"
        } else {
            "Companion"
        };
        ui.set_device_info_name(SharedString::from(n.name.as_str()));
        ui.set_device_info_role(SharedString::from(role));
        ui.set_device_info_pubkey_short(SharedString::from(format!("{:08X}", n.node_id)));
        ui.set_device_info_pubkey_full(SharedString::from(format!("sim-disc-{:08x}", n.node_id)));
        ui.set_device_info_rssi(n.rssi_dbm);
        ui.set_device_info_snr(SharedString::from("--"));
        ui.set_device_info_route(SharedString::from(n.route.as_str()));
        ui.set_device_info_last_seen(SharedString::from(format!("{}s ago", n.seen_secs)));
        ui.set_device_info_location(SharedString::new());
        let claimed = st.contacts.iter().any(|c| c.name == n.name && contact_claimed(st, c.node_id as i32));
        ui.set_device_info_claimed(claimed);
        ui.set_device_info_favorite(st.contacts.iter().any(|c| c.name == n.name && c.favorite));
        ui.set_device_info_saved(st.contacts.iter().any(|c| c.name == n.name));
        ui.set_device_info_avatar(SharedString::from(avatar_glyph(&n.name)));
        ui.set_device_info_accent(rgb_to_color(accent_rgb(n.node_id)));
        ui.set_device_info_from_discover(from_discover);
        return true;
    }
    false
}

fn build_app_shortcuts(chat_unread: i32, pinned_ids: &[String]) -> Vec<AppShortcut> {
    let is_pinned = |id: &str| pinned_ids.iter().any(|p| p == id);
    vec![
        AppShortcut {
            id: "chat".into(),
            label: "Chat".into(),
            glyph: "✉".into(),
            accent: rgb_to_color(0x34D399),
            badge: chat_unread,
            pinned: is_pinned("chat"),
        },
        AppShortcut {
            id: "contacts".into(),
            label: "Contacts".into(),
            glyph: "☺".into(),
            accent: rgb_to_color(0xA78BFA),
            badge: 0,
            pinned: is_pinned("contacts"),
        },
        AppShortcut {
            id: "map".into(),
            label: "Map".into(),
            glyph: "◎".into(),
            accent: rgb_to_color(0xFBBF24),
            badge: 0,
            pinned: is_pinned("map"),
        },
        AppShortcut {
            id: "mentions".into(),
            label: "Mentions".into(),
            glyph: "@".into(),
            accent: rgb_to_color(0xF59E0B),
            badge: 0,
            pinned: is_pinned("mentions"),
        },
        AppShortcut {
            id: "advertise".into(),
            label: "Advertise".into(),
            glyph: "▲".into(),
            accent: rgb_to_color(0xF97316),
            badge: 0,
            pinned: is_pinned("advertise"),
        },
        AppShortcut {
            id: "signal".into(),
            label: "Signal".into(),
            glyph: "▂".into(),
            accent: rgb_to_color(0x22C55E),
            badge: 0,
            pinned: is_pinned("signal"),
        },
        AppShortcut {
            id: "discover".into(),
            label: "Discover".into(),
            glyph: "◉".into(),
            accent: rgb_to_color(0x2DD4BF),
            badge: 0,
            pinned: is_pinned("discover"),
        },
        AppShortcut {
            id: "spectrum".into(),
            label: "Spectrum".into(),
            glyph: "≋".into(),
            accent: rgb_to_color(0xEC4899),
            badge: 0,
            pinned: is_pinned("spectrum"),
        },
        AppShortcut {
            id: "terminal".into(),
            label: "Terminal".into(),
            glyph: ">".into(),
            accent: rgb_to_color(0x38BDF8),
            badge: 0,
            pinned: is_pinned("terminal"),
        },
        AppShortcut {
            id: "admin".into(),
            label: "Admin".into(),
            glyph: "#".into(),
            accent: rgb_to_color(0xFACC15),
            badge: 0,
            pinned: is_pinned("admin"),
        },
        AppShortcut {
            id: "airtime".into(),
            label: "Airtime".into(),
            glyph: "◷".into(),
            accent: rgb_to_color(0x818CF8),
            badge: 0,
            pinned: is_pinned("airtime"),
        },
        AppShortcut {
            id: "gps".into(),
            label: "GPS".into(),
            glyph: "✦".into(),
            accent: rgb_to_color(0x34D399),
            badge: 0,
            pinned: is_pinned("gps"),
        },
        AppShortcut {
            id: "transfer".into(),
            label: "Contact Exchange".into(),
            glyph: "⇅".into(),
            accent: rgb_to_color(0x38BDF8),
            badge: 0,
            pinned: is_pinned("transfer"),
        },
        AppShortcut {
            id: "files".into(),
            label: "SD Files".into(),
            glyph: "▤".into(),
            accent: rgb_to_color(0xFBBF24),
            badge: 0,
            pinned: is_pinned("files"),
        },
        AppShortcut {
            id: "market".into(),
            label: "Market".into(),
            glyph: "⊞".into(),
            accent: rgb_to_color(0x38BDF8),
            badge: 0,
            pinned: is_pinned("market"),
        },
        AppShortcut {
            id: "settings".into(),
            label: "Settings".into(),
            glyph: "⚙".into(),
            accent: rgb_to_color(0x94A3B8),
            badge: 0,
            pinned: is_pinned("settings"),
        },
    ]
}

fn sync_apps(ui: &MetisMeshWindow, state: &SimState, chat_unread: i32) {
    let all = build_app_shortcuts(chat_unread, &state.pinned_ids);
    let pinned: Vec<AppShortcut> = all
        .iter()
        .filter(|a| a.pinned)
        .take(MAX_PINNED_APPS)
        .cloned()
        .collect();
    ui.set_pinned_count(pinned.len() as i32);
    ui.set_pinned_apps(ModelRc::new(VecModel::from(pinned)));
    ui.set_apps(ModelRc::new(VecModel::from(all)));
}

fn sync_conversations(ui: &MetisMeshWindow, state: &SimState) {
    let channels: Vec<ConversationItem> = state
        .conversations
        .iter()
        .filter(|c| c.kind == ConversationKind::Channel)
        .map(|c| to_conv_item(c, state.use_24h))
        .collect();
    let dms: Vec<ConversationItem> = state
        .conversations
        .iter()
        .filter(|c| c.kind == ConversationKind::Dm)
        .map(|c| to_conv_item(c, state.use_24h))
        .collect();

    let ch_unread: i32 = channels.iter().map(|c| c.unread).sum();
    let dm_unread: i32 = dms.iter().map(|c| c.unread).sum();
    let mention_count: i32 = state
        .conversations
        .iter()
        .filter(|c| c.has_mention && c.unread > 0)
        .count() as i32;

    ui.set_channels(ModelRc::new(VecModel::from(channels)));
    ui.set_dms(ModelRc::new(VecModel::from(dms)));
    ui.set_unread_channels(ch_unread);
    ui.set_unread_dms(dm_unread);
    ui.set_unread_mentions(mention_count);
    sync_apps(ui, state, ch_unread + dm_unread);
}

fn sync_open_thread(ui: &MetisMeshWindow, state: &SimState) {
    if state.open_conv_id < 0 {
        ui.set_open_conversation_id(-1);
        return;
    }

    if let Some(conv) = state
        .conversations
        .iter()
        .find(|c| c.id as i32 == state.open_conv_id)
    {
        ui.set_open_conversation_id(conv.id as i32);
        ui.set_open_conversation_title(SharedString::from(conv.title.as_str()));
        ui.set_open_conversation_scope(SharedString::from(conv.region_scope.as_str()));

        let emoji_icons = builtin_emoji_icons(ui);
        let member_channel_titles: Vec<String> = state
            .conversations
            .iter()
            .filter(|c| c.kind == ConversationKind::Channel)
            .map(|c| c.title.clone())
            .collect();
        let msgs: Vec<MessageItem> = state
            .messages
            .iter()
            .filter(|m| m.conversation_id == conv.id)
            .map(|m| to_msg_item(m, &state.contacts, state.use_24h, &emoji_icons, &member_channel_titles))
            .collect();
        ui.set_messages(ModelRc::new(VecModel::from(msgs)));
    }
}

fn sync_contacts(
    ui: &MetisMeshWindow,
    contacts_model: &Rc<VecModel<ContactItem>>,
    state: &SimState,
) {
    let q = state.contact_search.trim().to_ascii_lowercase();
    let mut matched: Vec<&Contact> = state
        .contacts
        .iter()
        .filter(|c| {
            // 0=All, 1=Repeaters, 2=Companions, 3=Rooms, 4=Favorites, 5=Has Location, 6=Direct 0-Hop
            let cat_ok = match state.contact_cat_filter {
                1 => c.kind == NodeKind::Repeater,
                2 => c.kind == NodeKind::Companion,
                3 => c.kind == NodeKind::Room,
                4 => c.favorite,
                5 => c.lat.is_some() && c.lon.is_some(),
                6 => c.hops == 0,
                _ => true,
            };
            let q_ok = q.is_empty() || c.name.to_ascii_lowercase().contains(&q);
            cat_ok && q_ok
        })
        .collect();

    // Sort: 0=Name A-Z, 1=Recently Heard, 2=Recent Message, 3=Nearest First, 4=Fewest Hops
    match state.contact_sort {
        0 => matched.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase())),
        1 => matched.sort_by(|a, b| a.last_heard.cmp(&b.last_heard)),
        2 => matched.sort_by(|a, b| {
            let a_has_dm = state.conversations.iter().any(|cv| cv.node_id == a.node_id);
            let b_has_dm = state.conversations.iter().any(|cv| cv.node_id == b.node_id);
            b_has_dm.cmp(&a_has_dm).then(a.last_heard.cmp(&b.last_heard))
        }),
        3 => matched.sort_by(|a, b| {
            let dist = |c: &Contact| match (c.lat, c.lon) {
                (Some(lat), Some(lon)) => {
                    let dlat = lat - 38.7521;
                    let dlon = lon - (-121.2880);
                    dlat * dlat + dlon * dlon
                }
                _ => f64::MAX,
            };
            dist(a).partial_cmp(&dist(b)).unwrap_or(std::cmp::Ordering::Equal)
        }),
        4 => matched.sort_by(|a, b| a.hops.cmp(&b.hops).then(b.rssi_dbm.cmp(&a.rssi_dbm))),
        _ => {}
    }

    let filtered: Vec<ContactItem> = matched
        .into_iter()
        .map(|c| to_contact_item(c, contact_claimed(state, c.node_id as i32)))
        .collect();
    contacts_model.set_vec(filtered);
    let gps_contacts: Vec<ContactItem> = state
        .contacts
        .iter()
        .filter(|c| c.lat.is_some() && c.lon.is_some())
        .map(|c| to_contact_item(c, contact_claimed(state, c.node_id as i32)))
        .collect();
    ui.set_map_contacts(ModelRc::new(VecModel::from(gps_contacts)));
    ui.set_total_contacts(state.contacts.len() as i32);
    ui.set_favorites_count(state.contacts.iter().filter(|c| c.favorite).count() as i32);
    let blocked: Vec<SharedString> = state.blocked_users.iter().map(|s| SharedString::from(s.as_str())).collect();
    ui.set_blocked_users(ModelRc::new(VecModel::from(blocked)));
}

/// Runs a finished passphrase operation and reports the outcome in the Settings status line.
/// Mirrors the firmware loop: a failure leaves the device's settings untouched.
fn run_passphrase_work(
    ui: &MetisMeshWindow,
    state: &Rc<RefCell<SimState>>,
    work: PendingPassphrase,
) {
    let status = match work.purpose() {
        Purpose::ClaimAdmin => {
            let password = String::from_utf8_lossy(work.passphrase()).into_owned();
            // Simulator stand-in for AnonReq login: reject obvious bad passwords.
            let pw_lc = password.to_ascii_lowercase();
            if pw_lc.is_empty() || pw_lc == "wrong" || pw_lc == "bad" {
                String::from("Claim failed: Wrong password — login rejected")
            } else {
            let mut st = state.borrow_mut();
            if let Some(id) = st.device_info_node.take() {
                // Resolve discover id -> contact node_id when needed.
                let node_id = st
                    .contacts
                    .iter()
                    .find(|c| c.node_id as i32 == id)
                    .map(|c| c.node_id as i32)
                    .or_else(|| {
                        st.discovered_nodes.iter().find(|n| n.id == id).and_then(|n| {
                            st.contacts
                                .iter()
                                .find(|c| c.name == n.name)
                                .map(|c| c.node_id as i32)
                                .or(Some(n.node_id as i32))
                        })
                    });
                if let Some(nid) = node_id {
                    // Ensure contact exists for discover claims.
                    if !st.contacts.iter().any(|c| c.node_id as i32 == nid) {
                        if let Some(n) = st
                            .discovered_nodes
                            .iter()
                            .find(|n| n.id == id || n.node_id as i32 == nid)
                            .cloned()
                        {
                            st.contacts.push(Contact {
                                node_id: n.node_id,
                                name: n.name.clone(),
                                kind: if n.name.contains("Rpt") || n.name.contains("Relay") || n.name.contains("Net") {
                                    NodeKind::Repeater
                                } else {
                                    NodeKind::Companion
                                },
                                favorite: false,
                                saved: true,
                                rssi_dbm: n.rssi_dbm as i16,
                                snr_db: 7.5,
                                hops: if n.route == "Direct" { 0 } else { 1 },
                                last_heard: "Just now".into(),
                                lat: None,
                                lon: None,
                            });
                        }
                    }
                    if let Some(c) = st.contacts.iter_mut().find(|c| c.node_id as i32 == nid) {
                        c.saved = true;
                    }
                    st.claimed_passwords.insert(nid, password.clone());
                    fake_repeater(&mut st, nid).admin_password = password;
                    let items: Vec<ContactItem> = st
                        .contacts
                        .iter()
                        .map(|c| to_contact_item(c, contact_claimed(&st, c.node_id as i32)))
                        .collect();
                    ui.set_contacts(ModelRc::new(VecModel::from(items)));
                    sync_discovered_nodes(ui, &st);
                    sync_admin_claimed(ui, &st);
                    let name = st.contacts.iter().find(|c| c.node_id as i32 == nid).map(|c| c.name.clone()).unwrap_or_else(|| "node".into());
                    format!("Claimed {name} (password verified).")
                } else {
                    "Claim target missing.".into()
                }
            } else {
                "No claim target.".into()
            }
            }
        }
        Purpose::Export => {
            let kb = state.borrow().kb_mode;
            let snapshot = read_settings(ui, kb);
            match backup_file::export(&snapshot, work.passphrase(), ui.get_save_to_sd()) {
                Ok(status) => status,
                Err(message) => message,
            }
        }
        Purpose::Import => match backup_file::import(work.passphrase(), ui.get_save_to_sd()) {
            Ok((name, restored)) => {
                apply_settings(ui, &restored);
                {
                    let mut st = state.borrow_mut();
                    st.kb_mode = restored.kb_backlight;
                    st.use_24h = restored.use_24h;
                }
                format!("Restored settings from {name}.")
            }
            Err(message) => message,
        },
    };
    passphrase_ui::finish(ui, work, &status);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Default to 2.5x scale on desktop so 320x240 renders as a crisp 800x600 window
    if std::env::var_os("SLINT_SCALE_FACTOR").is_none() {
        std::env::set_var("SLINT_SCALE_FACTOR", "2.5");
    }

    let ui = MetisMeshWindow::new()?;

    // Restore persisted settings before the first frame (mirrors the firmware boot path).
    // A corrupt file is replaced with defaults on the first save, as on the device.
    let (loaded_settings, rewrite_on_start) = match settings_file::load() {
        Ok(Some(s)) => (s, false),
        Ok(None) => (Settings::default(), false),
        Err(e) => {
            eprintln!("[SIM] settings file unreadable ({e}); restoring defaults");
            (Settings::default(), true)
        }
    };
    apply_settings(&ui, &loaded_settings);

    // Trackball spatial focus. Arrow keys drive it on the desktop exactly like the
    // T-Deck trackball steps; Enter taps the focused control while unlocked. The
    // timer runs the same per-frame tick and pointer flush the firmware loop uses.
    let focus = metis_mesh_ui::focus::FocusController::attach(&ui);
    // Hold Enter/Space on the lock screen for 3 s to unlock (same logic as the T-Deck).
    let unlock = metis_mesh_ui::unlock::UnlockController::attach(&ui);
    let focus_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let focus = focus.clone();
        let unlock = unlock.clone();
        let started = Instant::now();
        focus_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            if let Some(ui) = ui_weak.upgrade() {
                let now_ms = started.elapsed().as_millis() as u64;
                focus.flush_pointer(ui.window());
                unlock.tick(&ui, now_ms);
                focus.tick(&ui, now_ms);
            }
        });
    }

    let telemetry = initial_telemetry();

    let spark_model = Rc::new(VecModel::from(
        telemetry
            .rx_sparkline
            .iter()
            .zip(telemetry.tx_sparkline.iter())
            .map(|(&rx, &tx)| SparkBar {
                rx: rx as i32,
                tx: tx as i32,
            })
            .collect::<Vec<_>>(),
    ));
    ui.set_spark_bars(ModelRc::from(spark_model.clone()));
    ui.set_rssi_dbm(telemetry.rssi_dbm as i32);
    ui.set_snr_str(SharedString::from(format!("{:+.1} dB", telemetry.snr_db)));
    ui.set_nodes_heard(telemetry.nodes_heard as i32);
    ui.set_repeaters_heard(telemetry.repeaters_heard as i32);
    ui.set_airtime_pct(telemetry.airtime_pct as i32);
    ui.set_battery_v(SharedString::from(format!(
        "{:.2} V",
        f32::from(telemetry.battery_mv) / 1000.0
    )));
    ui.set_battery_raw_pct(telemetry.battery_pct as i32);

    // Battery Stats overlay: 24h history (10-min intervals) -> graph path and stats.
    let battery_history = initial_battery_history();
    let battery_stats = compute_stats(&battery_history);
    let battery_line = graph_path(&battery_history, BATTERY_GRAPH_W, BATTERY_GRAPH_H);
    ui.set_battery_has_data(!battery_line.is_empty());
    ui.set_battery_graph_img(metis_mesh_ui::graph_img::render_polyline_image(
        &battery_line,
        244,
        72,
        metis_mesh_ui::graph_img::ACCENT_CYAN,
        32,
    ));
    ui.set_battery_awake_cycles(battery_stats.awake_cycles as i32);
    ui.set_battery_screen_on_pct(i32::from(battery_stats.screen_on_pct));
    ui.set_battery_sleep_pct(i32::from(battery_stats.sleep_pct));

    let state = Rc::new(RefCell::new(SimState {
        conversations: initial_conversations(),
        messages: initial_messages(),
        contacts: initial_contacts(),
        claimed_passwords: HashMap::new(),
        device_info_node: None,
        admin_target: None,
        admin_logged_in: false,
        admin_is_admin: false,
        admin_section: 0,
        repeaters: HashMap::new(),
        mentions: initial_mentions(),
        discovered_nodes: Vec::new(),
        discover_countdown: 0,
        sd_nodes: initial_sd_nodes(),
        sd_cur_volume: StorageVolume::Sd,
        sd_cur_dir: None,
        pinned_ids: vec![
            "chat".to_string(),
            "contacts".to_string(),
            "map".to_string(),
            "mentions".to_string(),
            "files".to_string(),
            "settings".to_string(),
        ],
        open_conv_id: -1,
        kb_mode: loaded_settings.kb_backlight,
        contact_cat_filter: 0,
        contact_sort: 0,
        contact_search: String::new(),
        use_24h: loaded_settings.use_24h,
        blocked_users: Vec::new(),
        map_lat: 38.7521,
        map_lon: -121.2880,
        next_msg_id: 100,
        tick: 0,
    }));

    let entry_slot: Rc<EntrySlot> = Rc::new(RefCell::new(None));
    let queue: Rc<QueueSlot> = Rc::new(RefCell::new(None));

    // Debounced settings persistence (same policy as the firmware loop).
    let settings_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let started = Instant::now();
        let mut debouncer = SettingsDebouncer::new(loaded_settings.clone(), 1000);
        if rewrite_on_start {
            if settings_file::save(&loaded_settings).is_ok() {
                debouncer.on_saved();
            }
        }
        settings_timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
            if let Some(ui) = ui_weak.upgrade() {
                let kb = state.borrow().kb_mode;
                let snapshot = read_settings(&ui, kb);
                let now = started.elapsed().as_millis() as u64;
                if let Some(to_save) = debouncer.observe(now, &snapshot) {
                    match settings_file::save(&to_save) {
                        Ok(()) => debouncer.on_saved(),
                        Err(e) => eprintln!("[SIM] settings save failed (will retry): {e}"),
                    }
                }
            }
        });
    }

    let contacts_model = Rc::new(VecModel::<ContactItem>::default());
    ui.set_contacts(ModelRc::from(contacts_model.clone()));

    {
        let st = state.borrow();
        sync_conversations(&ui, &st);
        sync_contacts(&ui, &contacts_model, &st);
    }

    // Pin / Unpin app to Bottom Dock (cap 8, Home always pinned)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_toggle_pin_app(move |id| {
            let id_str = id.to_string();
            if id_str == "home" {
                return;
            }
            let mut st = state.borrow_mut();
            if let Some(pos) = st.pinned_ids.iter().position(|p| p == &id_str) {
                st.pinned_ids.remove(pos);
            } else if st.pinned_ids.len() < MAX_PINNED_APPS {
                st.pinned_ids.push(id_str);
            }
            let chat_unread: i32 = st.conversations.iter().map(|c| c.unread as i32).sum();
            if let Some(ui) = ui_weak.upgrade() {
                sync_apps(&ui, &st, chat_unread);
            }
        });
    }

    // Keyboard backlight cycle
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_cycle_kb_light(move || {
            let mut st = state.borrow_mut();
            st.kb_mode = st.kb_mode.next();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_kb_light_label(SharedString::from(st.kb_mode.label()));
            }
        });
    }

    // Brightness step (AW9364 1..16)
    ui.on_brightness_changed(|step| {
        println!("[SIM HAL] GPIO42 AW9364 backlight stepped to {step}/16");
    });

    // Open conversation thread
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_open_conversation(move |id| {
            let mut st = state.borrow_mut();
            st.open_conv_id = id;
            if let Some(conv) = st.conversations.iter_mut().find(|c| c.id as i32 == id) {
                conv.unread = 0;
                conv.has_mention = false;
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_conversations(&ui, &st);
                sync_open_thread(&ui, &st);
            }
        });
    }

    // Close thread back to Channels | DMs inbox
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_close_conversation(move || {
            let mut st = state.borrow_mut();
            st.open_conv_id = -1;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_open_conversation_id(-1);
            }
        });
    }

    // Hold-and-swipe-left Delete conversation
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_delete_conversation(move |id| {
            let mut st = state.borrow_mut();
            st.conversations.retain(|c| c.id as i32 != id);
            st.messages.retain(|m| m.conversation_id as i32 != id);
            if st.open_conv_id == id {
                st.open_conv_id = -1;
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_conversations(&ui, &st);
            }
        });
    }

    // Join / Create Channel from the `+` button in Channels inbox
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_join_channel(move |raw_name, is_private, secret_hex| {
            let trimmed = raw_name.trim();
            if trimmed.is_empty() {
                return;
            }
            if is_private && !secret_hex.trim().is_empty()
                && metis_mesh_core::meshcore::ChannelSecret::from_hex(secret_hex.trim()).is_none()
            {
                return;
            }
            let title = if !is_private && !trimmed.starts_with('#') {
                format!("#{trimmed}")
            } else {
                trimmed.to_string()
            };
            let mut st = state.borrow_mut();
            let id = if let Some(existing) = st
                .conversations
                .iter()
                .find(|c| c.kind == ConversationKind::Channel && c.title.eq_ignore_ascii_case(&title))
            {
                existing.id as i32
            } else {
                let next_id = st.conversations.iter().map(|c| c.id).max().unwrap_or(0) + 1;
                st.conversations.push(Conversation {
                    id: next_id,
                    node_id: 0,
                    kind: ConversationKind::Channel,
                    title: title.clone(),
                    region_scope: if is_private { "Private".into() } else { "Flood".into() },
                    last_preview: if is_private {
                        "Private AES-128 channel".into()
                    } else {
                        format!("Joined {title}")
                    },
                    last_time: "now".into(),
                    unread: 0,
                    has_mention: false,
                });
                next_id as i32
            };
            st.open_conv_id = id;
            if let Some(ui) = ui_weak.upgrade() {
                sync_conversations(&ui, &st);
                sync_open_thread(&ui, &st);
            }
        });
    }

    // Send outgoing message from Q10 composer bar
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_send_message(move |text| {
            let body = text.trim().to_string();
            if body.is_empty() {
                return;
            }
            let mut st = state.borrow_mut();
            let conv_id = st.open_conv_id;
            if conv_id < 0 {
                return;
            }
            let msg_id = st.next_msg_id;
            st.next_msg_id += 1;

            st.messages.push(ChatMessage {
                id: msg_id,
                conversation_id: conv_id as u32,
                sender_node_id: 1,
                sender_name: LOCAL_NODE_NAME.to_string(),
                body: body.clone(),
                timestamp: "11:16".to_string(),
                hops: 0,
                outgoing: true,
                status: "Sent".to_string(),
                reaction: String::new(),
            });

            if let Some(conv) = st.conversations.iter_mut().find(|c| c.id as i32 == conv_id) {
                conv.last_preview = body;
                conv.last_time = "11:16".to_string();
            }

            if let Some(ui) = ui_weak.upgrade() {
                sync_conversations(&ui, &st);
                sync_open_thread(&ui, &st);
            }
        });
    }

    // Load RX heard log when user holds down on a Sent bubble
    {
        let ui_weak = ui.as_weak();
        ui.on_load_heard_log(move |_msg_id| {
            let entries = vec![
                RxHeardEntry { node_name: SharedString::from("KG6LOE-Fairview Valley"), snr: SharedString::from("+2.2 dB"), positive: true },
                RxHeardEntry { node_name: SharedString::from("Rose01-Hesperia-rptr"), snr: SharedString::from("+12.0 dB"), positive: true },
                RxHeardEntry { node_name: SharedString::from("N6RPG Phelan"), snr: SharedString::from("-8.0 dB"), positive: false },
                RxHeardEntry { node_name: SharedString::from("SurLaTable - WCMesh.com"), snr: SharedString::from("-8.0 dB"), positive: false },
                RxHeardEntry { node_name: SharedString::from("SummitR1 Repeater"), snr: SharedString::from("+6.5 dB"), positive: true },
                RxHeardEntry { node_name: SharedString::from("Heltec 4 Apple Valley"), snr: SharedString::from("-4.5 dB"), positive: false },
                RxHeardEntry { node_name: SharedString::from("Crestline-01"), snr: SharedString::from("-8.0 dB"), positive: false },
                RxHeardEntry { node_name: SharedString::from("Arrowhead-01"), snr: SharedString::from("-4.5 dB"), positive: false },
                RxHeardEntry { node_name: SharedString::from("KG6LOE - Sycamore Rocks"), snr: SharedString::from("+2.2 dB"), positive: true },
            ];
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_rx_heard_log(ModelRc::new(VecModel::from(entries)));
            }
        });
    }

    // Message long-press overlay actions (copy, ack, block, delete)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_message_action(move |msg_id, action| {
            let act = action.as_str();
            let mut st = state.borrow_mut();
            match act {
                "delete" => {
                    st.messages.retain(|m| m.id as i32 != msg_id);
                    if let Some(ui) = ui_weak.upgrade() {
                        sync_open_thread(&ui, &st);
                    }
                }
                "ack" => {
                    if let Some(m) = st.messages.iter_mut().find(|m| m.id as i32 == msg_id) {
                        m.status = "ACKed".to_string();
                    }
                    if let Some(ui) = ui_weak.upgrade() {
                        sync_open_thread(&ui, &st);
                    }
                }
                "block" => {
                    if let Some(sender) = st
                        .messages
                        .iter()
                        .find(|m| m.id as i32 == msg_id)
                        .map(|m| m.sender_name.clone())
                    {
                        st.messages.retain(|m| m.sender_name != sender);
                        if let Some(ui) = ui_weak.upgrade() {
                            sync_open_thread(&ui, &st);
                        }
                    }
                }
                _ => {} // "copy" handled / logged
            }
        });
    }

    // Save inline shared contact chip (`[ + Add <Name> ]` -> `✓ Saved`)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        ui.on_save_shared_contact(move |_msg_id, name| {
            let mut st = state.borrow_mut();
            let name_str = name.to_string();
            if !st
                .contacts
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(&name_str))
            {
                let next_id = 900 + st.contacts.len() as u32;
                st.contacts.insert(
                    0,
                    Contact {
                        node_id: next_id,
                        name: name_str,
                        kind: NodeKind::Repeater,
                        favorite: false,
                        saved: true,
                        rssi_dbm: -88,
                        snr_db: 5.0,
                        hops: 1,
                        last_heard: "Saved".to_string(),
                        lat: None,
                        lon: None,
                    },
                );
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_open_thread(&ui, &st);
                sync_contacts(&ui, &contacts_model, &st);
            }
        });
    }

    // Jump to Map & drop GPS pin (pauses Auto-Follow)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_open_gps_pin(move |lat, lon, label| {
            let lat64 = f64::from(lat);
            let lon64 = f64::from(lon);
            {
                let mut st = state.borrow_mut();
                st.map_lat = lat64;
                st.map_lon = lon64;
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_map_pin_label(label);
                ui.set_map_coords_label(SharedString::from(format_coords(lat64, lon64)));
                ui.set_map_auto_follow(false);
                ui.set_active_app("map".into());
                refresh_map(&ui, lat64, lon64);
            }
        });
    }

    // Filter contacts by category & live Q10 search
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        ui.on_filter_contacts(move |filt, sort, query| {
            let mut st = state.borrow_mut();
            st.contact_cat_filter = filt;
            st.contact_sort = sort;
            st.contact_search = query.to_string();
            if let Some(ui) = ui_weak.upgrade() {
                sync_contacts(&ui, &contacts_model, &st);
            }
        });
    }

    // Add contact (manual or pasted meshcore:// URI)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        ui.on_add_contact(move |name, key| {
            let mut st = state.borrow_mut();
            let raw_name = name.trim();
            let display = if !raw_name.is_empty() {
                raw_name.to_string()
            } else {
                key.trim()
                    .trim_start_matches("meshcore://contact/")
                    .split('#')
                    .next()
                    .unwrap_or("NewNode")
                    .to_string()
            };
            let next_id = st.contacts.iter().map(|c| c.node_id).max().unwrap_or(500) + 1;
            st.contacts.insert(
                0,
                Contact {
                    node_id: next_id,
                    name: display,
                    kind: NodeKind::Companion,
                    favorite: false,
                    saved: true,
                    rssi_dbm: -88,
                    snr_db: 5.0,
                    hops: 0,
                    last_heard: "Just now".to_string(),
                    lat: None,
                    lon: None,
                },
            );
            if let Some(ui) = ui_weak.upgrade() {
                sync_contacts(&ui, &contacts_model, &st);
            }
        });
    }

    // Delete contact (from Select-to-Delete mode)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        ui.on_delete_contact(move |node_id| {
            let mut st = state.borrow_mut();
            st.contacts.retain(|c| c.node_id as i32 != node_id);
            if let Some(ui) = ui_weak.upgrade() {
                sync_contacts(&ui, &contacts_model, &st);
            }
        });
    }

    // Block contact (from Block User mode or Swipe-Left)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        ui.on_block_contact(move |node_id| {
            let mut st = state.borrow_mut();
            if let Some(name) = st
                .contacts
                .iter()
                .find(|c| c.node_id as i32 == node_id)
                .map(|c| c.name.clone())
            {
                if !st.blocked_users.contains(&name) {
                    st.blocked_users.push(name);
                }
            }
            st.contacts.retain(|c| c.node_id as i32 != node_id);
            st.conversations.retain(|cv| cv.node_id as i32 != node_id);
            if let Some(ui) = ui_weak.upgrade() {
                sync_contacts(&ui, &contacts_model, &st);
                sync_conversations(&ui, &st);
            }
        });
    }

    // Unblock user from Settings -> Contacts -> Blocked Users
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        ui.on_unblock_user(move |name| {
            let mut st = state.borrow_mut();
            let target = name.to_string();
            st.blocked_users.retain(|b| b != &target);
            if let Some(ui) = ui_weak.upgrade() {
                sync_contacts(&ui, &contacts_model, &st);
            }
        });
    }

    // Live 12h AM/PM <-> 24h clock format toggle from Settings
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_clock_format_changed(move |use_24h| {
            let mut st = state.borrow_mut();
            st.use_24h = use_24h;
            if let Some(ui) = ui_weak.upgrade() {
                sync_conversations(&ui, &st);
                sync_open_thread(&ui, &st);
            }
        });
    }

/// Fast case-insensitive subsequence fuzzy matcher ("smr" matches "SummitR1").
fn fuzzy_matches(haystack: &str, needle: &str) -> bool {
    let q = needle.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    let mut chars = q.chars();
    let mut current = match chars.next() {
        Some(c) => c,
        None => return true,
    };
    for h in haystack.to_ascii_lowercase().chars() {
        if h == current {
            match chars.next() {
                Some(next) => current = next,
                None => return true,
            }
        }
    }
    false
}

/// Counts PNG tiles in the simulated SD tile cache (`.cache/sd_maps`).
fn count_sim_tiles() -> u32 {
    fn walk(dir: &std::path::Path) -> u32 {
        let mut n = 0;
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    n += walk(&p);
                } else if p.extension().is_some_and(|x| x == "png") {
                    n += 1;
                }
            }
        }
        n
    }
    walk(std::path::Path::new(".cache/sd_maps"))
}

/// Mirrors the firmware Maps gate: Wi-Fi connected AND tiles on SD, in that
/// order (sim Wi-Fi toggle = connected; sim SD = `sd-card-mounted`).
fn push_sim_map_availability(ui: &MetisMeshWindow) {
    let tiles = count_sim_tiles();
    let avail = if !ui.get_wifi_on() {
        1
    } else if !ui.get_sd_card_mounted() {
        2
    } else if tiles > 0 {
        0
    } else {
        3
    };
    ui.set_map_availability(avail);
    ui.set_map_tiles_on_sd(tiles as i32);
}

fn refresh_map(ui: &MetisMeshWindow, lat: f64, lon: f64) {
    push_sim_map_availability(ui);
    let zoom = ui.get_map_zoom().clamp(6, 16) as u32;
    let topo = ui.get_map_topo();
    let night = ui.get_map_night_mode();
    let wifi = ui.get_wifi_on();
    let (img_opt, count) = tiles::render_map_viewport(lat, lon, zoom, topo, night, wifi);
    if let Some(img) = img_opt {
        ui.set_map_tile_image(img);
        ui.set_map_has_tile_image(true);
        let src = if topo { "OpenTopoMap" } else { "OSM" };
        ui.set_map_tile_status(SharedString::from(format!(
            "{src} Z{zoom} • {count} tiles cached (.cache/sd_maps)"
        )));
    } else {
        ui.set_map_has_tile_image(false);
        ui.set_map_tile_status(SharedString::from(if wifi {
            "No tiles loaded • Check network"
        } else {
            "Offline • Enable Wi-Fi to fetch OSM tiles"
        }));
    }
    ui.set_map_coords_label(SharedString::from(format!("{lat:.4}, {lon:.4}")));
    // Project pins with the same core math the firmware uses.
    let mut pins = vec![MapPin {
        name: SharedString::new(),
        x: 160,
        y: 108,
        favorite: false,
        is_self: true,
    }];
    for c in ui.get_map_contacts().iter() {
        if !c.has_gps {
            continue;
        }
        let (x, y) = metis_mesh_core::map_tiles::project_to_viewport(
            lat,
            lon,
            f64::from(c.lat),
            f64::from(c.lon),
            zoom,
            320,
            216,
        );
        if (-70..=390).contains(&x) && (-20..=236).contains(&y) {
            pins.push(MapPin {
                name: c.name.clone(),
                x,
                y,
                favorite: c.favorite,
                is_self: false,
            });
        }
    }
    ui.set_map_pins(ModelRc::new(VecModel::from(pins)));
    push_sim_map_availability(ui);
}

    // Wi-Fi gated offline map tile download to SD card (.pack)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_download_map_tiles(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_wifi_on() {
                    ui.set_map_downloading(true);
                    ui.set_map_download_detail(SharedString::from("Downloading tiles for this view…"));
                    let st = state.borrow();
                    refresh_map(&ui, st.map_lat, st.map_lon);
                    ui.set_map_downloading(false);
                    let n = count_sim_tiles();
                    ui.set_map_download_detail(SharedString::from(format!("Saved {n} tile(s) on SD")));
                } else {
                    ui.set_map_tile_status(SharedString::from("Wi-Fi OFF — cannot download tiles"));
                    ui.set_map_download_detail(SharedString::from("Wi-Fi is not connected"));
                    push_sim_map_availability(&ui);
                }
            }
        });
    }

    // Refresh map tiles on zoom / night-mode / topo toggle / reload
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_refresh_map_tiles(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let st = state.borrow();
                refresh_map(&ui, st.map_lat, st.map_lon);
            }
        });
    }

    // Pan: shift the sim center by the drag offset (same core math as the
    // firmware), then re-render — newly exposed tiles download when Wi-Fi
    // is on, tiles already in .cache are reused.
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_pan_map(move |dx, dy| {
            if let Some(ui) = ui_weak.upgrade() {
                let (lat, lon) = {
                    let mut st = state.borrow_mut();
                    if dx.abs() >= 6.0 || dy.abs() >= 6.0 {
                        let zoom = ui.get_map_zoom().clamp(6, 16) as u32;
                        let shifted = metis_mesh_core::map_tiles::shift_center_px(
                            st.map_lat,
                            st.map_lon,
                            zoom,
                            f64::from(dx),
                            f64::from(dy),
                        );
                        st.map_lat = shifted.0;
                        st.map_lon = shifted.1;
                    }
                    (st.map_lat, st.map_lon)
                };
                refresh_map(&ui, lat, lon);
            }
        });
    }

    // Firmware parity: while Maps is open with Wi-Fi on, an SD card
    // present, and no tiles cached yet, download the current view
    // automatically instead of waiting for the Download button.
    let map_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        map_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_active_app().as_str() != "map" {
                    return;
                }
                if ui.get_wifi_on()
                    && ui.get_sd_card_mounted()
                    && count_sim_tiles() == 0
                    && !ui.get_map_downloading()
                {
                    ui.set_map_downloading(true);
                    ui.set_map_download_detail(SharedString::from(
                        "Downloading tiles for this view…",
                    ));
                    let st = state.borrow();
                    refresh_map(&ui, st.map_lat, st.map_lon);
                    ui.set_map_downloading(false);
                    let n = count_sim_tiles();
                    ui.set_map_download_detail(SharedString::from(format!(
                        "Saved {n} tile(s) on SD"
                    )));
                } else {
                    // Keep the availability gate in sync with the toggles.
                    push_sim_map_availability(&ui);
                }
            }
        });
    }

    // Initial Maps gate state (default center matches SimState::default).
    refresh_map(&ui, 38.7521, -121.2880);

    // System: Factory Reset, Export/Import SD Backups
    {
        let ui_weak = ui.as_weak();
        let backup_state = state.clone();
        let state = state.clone();
        ui.on_factory_reset_requested(move || {
            let mut st = state.borrow_mut();
            st.conversations.clear();
            st.contacts.clear();
            st.messages.clear();
            // Factory reset also restores every persisted setting to its default.
            st.kb_mode = KeyboardBacklightMode::Auto;
            st.use_24h = false;
            if let Some(ui) = ui_weak.upgrade() {
                apply_settings(&ui, &Settings::default());
                ui.set_backup_status(SharedString::from("Factory defaults restored."));
                ui.set_channels(ModelRc::new(VecModel::from(Vec::<ConversationItem>::new())));
                ui.set_dms(ModelRc::new(VecModel::from(Vec::<ConversationItem>::new())));
                ui.set_contacts(ModelRc::new(VecModel::from(Vec::<ContactItem>::new())));
                ui.set_messages(ModelRc::new(VecModel::from(Vec::<MessageItem>::new())));
                ui.set_unread_channels(0);
                ui.set_unread_dms(0);
                ui.set_unread_mentions(0);
                ui.set_battery_saver(false);
                ui.set_battery_full_mv(0);
            }
        });
        // Encrypted backups: the same passphrase overlay and rules as the device. The work
        // runs from a short single-shot timer so the "Working" frame is painted first.
        // `entry_slot` / `queue` live at main scope (shared with ClaimAdmin).
        ui.on_export_backup_sd({
            let ui_weak = ui.as_weak();
            let slot = entry_slot.clone();
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    passphrase_ui::open(&ui, &slot, Purpose::Export);
                }
            }
        });
        // Firmware install only exists on the device (it flashes the OTA partitions).
        ui.on_install_firmware({
            let ui_weak = ui.as_weak();
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_firmware_status(SharedString::from(
                        "Firmware install runs on the device only.",
                    ));
                }
            }
        });
        ui.on_import_backup_sd({
            let ui_weak = ui.as_weak();
            let slot = entry_slot.clone();
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    passphrase_ui::open(&ui, &slot, Purpose::Import);
                }
            }
        });
        ui.on_passphrase_char({
            let ui_weak = ui.as_weak();
            let slot = entry_slot.clone();
            move |text| {
                if let Some(ui) = ui_weak.upgrade() {
                    passphrase_ui::type_text(&ui, &slot, text.as_str());
                }
            }
        });
        ui.on_passphrase_backspace({
            let ui_weak = ui.as_weak();
            let slot = entry_slot.clone();
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    passphrase_ui::backspace(&ui, &slot);
                }
            }
        });
        ui.on_passphrase_cancel({
            let ui_weak = ui.as_weak();
            let slot = entry_slot.clone();
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    passphrase_ui::close(&ui, &slot);
                    ui.set_backup_status(SharedString::from("Backup cancelled."));
                }
            }
        });
        ui.on_passphrase_submit({
            let ui_weak = ui.as_weak();
            let slot = entry_slot.clone();
            let queue = queue.clone();
            let state = backup_state;
            move || {
                let Some(ui) = ui_weak.upgrade() else { return };
                passphrase_ui::submit(&ui, &slot, &queue);
                if queue.borrow().is_some() {
                    let ui_weak = ui_weak.clone();
                    let queue = queue.clone();
                    let state = state.clone();
                    Timer::single_shot(Duration::from_millis(80), move || {
                        let Some(ui) = ui_weak.upgrade() else { return };
                        let work = queue.borrow_mut().take();
                        if let Some(work) = work {
                            run_passphrase_work(&ui, &state, work);
                        }
                    });
                }
            }
        });
    }

    // OS-wide Toast framework (auto-dismisses after 3 seconds)
    let toast_timer = Rc::new(Timer::default());
    let trigger_toast = {
        let ui_weak = ui.as_weak();
        let toast_timer = toast_timer.clone();
        move |title: &str, message: &str, kind: &str| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_toast_title(SharedString::from(title));
                ui.set_toast_message(SharedString::from(message));
                ui.set_toast_kind(SharedString::from(kind));
                ui.set_toast_visible(true);
                let ui_weak2 = ui_weak.clone();
                toast_timer.start(TimerMode::SingleShot, Duration::from_secs(3), move || {
                    if let Some(ui) = ui_weak2.upgrade() {
                        ui.set_toast_visible(false);
                    }
                });
            }
        }
    };
    {
        let trigger_toast = trigger_toast.clone();
        ui.on_show_toast(move |title, message, kind| {
            trigger_toast(title.as_str(), message.as_str(), kind.as_str());
        });
    }
    {
        let trigger_toast = trigger_toast.clone();
        ui.on_send_advert(move |mode| {
            if mode.as_str() == "flood" {
                trigger_toast(
                    "📡 Flood Advert Sent",
                    "Relaying node advert across mesh (multi-hop)",
                    "success",
                );
            } else {
                trigger_toast(
                    "📍 Zero-Hop Advert Sent",
                    "Broadcast to direct neighbors (0 hops)",
                    "info",
                );
            }
        });
    }

    // @Mentions app: initial sync, swipe-delete, and clear by age (1/7/30 days or all)
    sync_mentions(&ui, &state.borrow());
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_delete_mention(move |mention_id| {
            let mut st = state.borrow_mut();
            st.mentions.retain(|m| m.id != mention_id);
            if let Some(ui) = ui_weak.upgrade() {
                sync_mentions(&ui, &st);
            }
            trigger_toast("Mention Deleted", "Removed from @Mentions list", "info");
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_clear_mentions(move |days| {
            let mut st = state.borrow_mut();
            let before = st.mentions.len();
            if days <= 0 {
                st.mentions.clear();
            } else {
                st.mentions.retain(|m| m.age_days < days);
            }
            let removed = before.saturating_sub(st.mentions.len());
            if let Some(ui) = ui_weak.upgrade() {
                sync_mentions(&ui, &st);
            }
            let msg = if days <= 0 {
                format!("Cleared all {removed} mentions")
            } else {
                format!("Removed {removed} mentions older than {days}d")
            };
            trigger_toast("@Mentions Cleared", &msg, "success");
        });
    }

    // Airtime app: live 1s rolling utilization history (24 samples) + KPIs
    let air_samples: Rc<RefCell<Vec<f32>>> = Rc::new(RefCell::new(vec![
        3.2, 4.0, 3.8, 5.1, 6.4, 4.9, 4.1, 3.5, 4.2, 7.8, 6.2, 4.5,
        3.9, 4.4, 5.2, 4.8, 3.7, 4.1, 6.0, 5.5, 4.3, 3.8, 4.2, 4.6,
    ]));
    let air_tx_secs: Rc<RefCell<f32>> = Rc::new(RefCell::new(18.4));
    let air_rx_secs: Rc<RefCell<f32>> = Rc::new(RefCell::new(142.0));
    let air_tx_pkts: Rc<RefCell<u32>> = Rc::new(RefCell::new(142));
    let air_rx_pkts: Rc<RefCell<u32>> = Rc::new(RefCell::new(618));
    let air_err_pkts: Rc<RefCell<u32>> = Rc::new(RefCell::new(2));
    let air_tick: Rc<RefCell<u32>> = Rc::new(RefCell::new(0));

    let sync_airtime = {
        let air_samples = air_samples.clone();
        let air_tx_secs = air_tx_secs.clone();
        let air_rx_secs = air_rx_secs.clone();
        let air_tx_pkts = air_tx_pkts.clone();
        let air_rx_pkts = air_rx_pkts.clone();
        let air_err_pkts = air_err_pkts.clone();
        move |ui: &MetisMeshWindow| {
            let samples = air_samples.borrow();
            let mut path = String::new();
            let n = samples.len().max(2);
            let mut sum = 0.0_f32;
            let mut peak = 0.0_f32;
            for (i, &pct) in samples.iter().enumerate() {
                sum += pct;
                if pct > peak {
                    peak = pct;
                }
                let x = (i as f32) * (266.0 / (n - 1) as f32);
                let y = 42.0 - (pct.clamp(0.0, 25.0) / 25.0) * 42.0;
                let cmd = if i == 0 { 'M' } else { 'L' };
                use std::fmt::Write as _;
                let _ = write!(path, "{cmd} {x:.1} {y:.1} ");
            }
            let avg = if samples.is_empty() { 0.0 } else { sum / samples.len() as f32 };
            let tx_s = *air_tx_secs.borrow();
            let rx_s = *air_rx_secs.borrow();
            let total_s = (tx_s + rx_s).max(0.1);
            let rx_split = ((rx_s / total_s) * 100.0).round().clamp(0.0, 100.0) as i32;
            let tx_split = (100 - rx_split).max(0);
            let budget = (100.0 - avg).clamp(0.0, 100.0);
            let errs = *air_err_pkts.borrow();

            ui.set_air_avg_str(SharedString::from(format!("{avg:.1}%")));
            ui.set_air_peak_str(SharedString::from(format!("{peak:.1}%")));
            ui.set_air_tx_str(SharedString::from(format!("{tx_s:.1} s")));
            ui.set_air_rx_str(SharedString::from(format!("{rx_s:.0} s")));
            ui.set_air_rx_split_pct(rx_split);
            ui.set_air_tx_split_pct(tx_split);
            ui.set_air_budget_str(SharedString::from(format!("{budget:.1}%")));
            ui.set_air_budget_tx_str(SharedString::from(format!("{} pkt", *air_tx_pkts.borrow())));
            ui.set_air_budget_rx_str(SharedString::from(format!("{} pkt", *air_rx_pkts.borrow())));
            ui.set_air_budget_err_str(SharedString::from(format!("{errs}")));
            ui.set_air_has_errors(errs > 0);
            ui.set_air_high_load(avg >= 10.0);
            ui.set_air_graph_img(metis_mesh_ui::graph_img::render_polyline_image(
                &path,
                266,
                42,
                metis_mesh_ui::graph_img::ACCENT_CYAN,
                32,
            ));
        }
    };
    sync_airtime(&ui);
    let airtime_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let air_samples = air_samples.clone();
        let air_tx_secs = air_tx_secs.clone();
        let air_rx_secs = air_rx_secs.clone();
        let air_tx_pkts = air_tx_pkts.clone();
        let air_rx_pkts = air_rx_pkts.clone();
        let air_err_pkts = air_err_pkts.clone();
        let air_tick = air_tick.clone();
        airtime_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_active_app().as_str() != "airtime" {
                    return;
                }
                let mut t = air_tick.borrow_mut();
                *t = t.wrapping_add(1);
                let burst = if *t % 5 == 0 { 4.5 } else { 0.0 };
                let next_val = (3.4 + ((*t * 7) % 5) as f32 * 0.6 + burst).clamp(1.5, 22.0);
                {
                    let mut s = air_samples.borrow_mut();
                    s.remove(0);
                    s.push(next_val);
                }
                if *t % 5 == 0 {
                    *air_tx_secs.borrow_mut() += 0.4;
                    *air_tx_pkts.borrow_mut() += 1;
                } else {
                    *air_tx_secs.borrow_mut() += 0.1;
                }
                *air_rx_secs.borrow_mut() += 0.6;
                if *t % 2 == 0 {
                    *air_rx_pkts.borrow_mut() += 1;
                }
                if *t % 25 == 0 {
                    *air_err_pkts.borrow_mut() += 1;
                }
                sync_airtime(&ui);
            }
        });
    }

    // GPS & Compass is now a standalone `.mapp` bundle (`market/apps/GPS.MAP`).

    // Transfer app: BLE contact exchange. Simulated peers/incoming contact,
    // but accepting the incoming contact really adds it to the contacts list.
    let xfer_screen: Rc<RefCell<(String, String)>> =
        Rc::new(RefCell::new((String::new(), String::new())));
    let xfer_open_since: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
    let xfer_incoming_due: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
    let xfer_send_due: Rc<RefCell<Option<(Instant, String)>>> = Rc::new(RefCell::new(None));
    let xfer_timed_out: Rc<Cell<bool>> = Rc::new(Cell::new(false));

    {
        let ui_weak = ui.as_weak();
        ui.on_transfer_scan(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if !ui.get_bt_on() {
                    ui.invoke_show_toast(
                        SharedString::from("Contact Exchange"),
                        SharedString::from("Turn Bluetooth on first"),
                        SharedString::from("warning"),
                    );
                } else {
                    ui.set_transfer_peers(sim_xfer_peers());
                    ui.set_transfer_status(SharedString::from(
                        "Nearby devices — tap Exchange to swap cards",
                    ));
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_transfer_enable_bt(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_bt_on(true);
                let mode = ui.get_transfer_mode().to_string();
                ui.set_transfer_status(SharedString::from(if mode == "send" {
                    "Bluetooth on — tap Scan for receivers"
                } else {
                    "Bluetooth on — advertising (simulated)"
                }));
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_wifi_scan(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let demo_aps = vec![
                    WifiNetworkItem { ssid: "MeshHome-2.4G".into(), rssi: "-54 dBm".into(), secured: true },
                    WifiNetworkItem { ssid: "Phone-Hotspot".into(), rssi: "-61 dBm".into(), secured: true },
                    WifiNetworkItem { ssid: "TrailCamp-AP".into(), rssi: "-68 dBm".into(), secured: false },
                ];
                ui.set_wifi_networks(ModelRc::new(VecModel::from(demo_aps)));
                ui.set_wifi_scanning(false);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_wifi_connect(move |ssid, pass| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_wifi_saved_passphrase(pass);
                ui.set_wifi_status(SharedString::from(format!("Connected: {ssid}")));
                ui.invoke_show_toast(
                    SharedString::from("Wi-Fi Connected"),
                    ssid,
                    SharedString::from("success"),
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_wifi_disconnect(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_wifi_ssid(SharedString::from(""));
                ui.set_wifi_saved_passphrase(SharedString::from(""));
                ui.set_wifi_status(SharedString::from("Disconnected"));
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_bt_scan(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let demo_ble = vec![
                    BleDeviceItem { name: "iPhone-16 (MeshCore)".into(), addr: "AA:BB:CC:11:22:33".into(), rssi: "-49 dBm".into(), companion: true },
                    BleDeviceItem { name: "Pixel-9 (Companion)".into(), addr: "DD:EE:FF:44:55:66".into(), rssi: "-58 dBm".into(), companion: true },
                ];
                ui.set_bt_devices(ModelRc::new(VecModel::from(demo_ble)));
                ui.set_bt_scanning(false);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.set_installed_theme_packs(ModelRc::new(VecModel::from(vec![
            SharedString::from("Solar Amber"),
        ])));
        ui.on_cycle_theme_pack(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_theme_pack().is_empty() {
                    let demo = metis_mesh_core::theme_pack::ThemePack {
                        name: String::from("Solar Amber"),
                        author: String::from("Metis"),
                        light_mode: Some(false),
                        card_gradient: Some(true),
                        bg_mode: Some(String::from("Gradient")),
                        bg_grad_start: Some(0xFF2B1B0E),
                        bg_grad_end: Some(0xFF0C0804),
                        card_tint: Some(0xCC24160A),
                        accent: Some(0xFFF59E0B),
                        accent_soft: Some(0x33D97706),
                        ..Default::default()
                    };
                    ui.set_theme_pack(SharedString::from("Solar Amber"));
                    metis_mesh_ui::pack_bridge::apply_theme_pack(&ui, Some(&demo));
                } else {
                    ui.set_theme_pack(SharedString::from(""));
                    metis_mesh_ui::pack_bridge::apply_theme_pack(&ui, None);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_bt_forget(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_bt_bond_count(0);
                ui.invoke_show_toast(
                    SharedString::from("Bluetooth LE"),
                    SharedString::from("Bonded phones cleared"),
                    SharedString::from("info"),
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_bt_pair(move |name, _pin| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_bt_status(SharedString::from(format!("Paired: {name}")));
                ui.invoke_show_toast(
                    SharedString::from("Bluetooth LE"),
                    SharedString::from(format!("Selected {name}")),
                    SharedString::from("info"),
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let xfer_send_due = xfer_send_due.clone();
        ui.on_transfer_send_to(move |idx| {
            if let Some(ui) = ui_weak.upgrade() {
                if !ui.get_bt_on() {
                    ui.invoke_show_toast(
                        SharedString::from("Contact Exchange"),
                        SharedString::from("Turn Bluetooth on first"),
                        SharedString::from("warning"),
                    );
                    return;
                }
                let peer_name = if idx == 1 { "Cabin-TDeck" } else { "T-Deck-Bravo" };
                ui.set_transfer_status(SharedString::from(format!(
                    "Sending your card to {peer_name}…"
                )));
                *xfer_send_due.borrow_mut() =
                    Some((Instant::now() + Duration::from_millis(1400), peer_name.to_string()));
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        ui.on_transfer_decide(move |ok| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_transfer_incoming_open(false);
                if ok {
                    {
                        let mut st = state.borrow_mut();
                        if !st.contacts.iter().any(|c| c.name == "Summit-TDeck-7") {
                            let next_id =
                                st.contacts.iter().map(|c| c.node_id).max().unwrap_or(500) + 1;
                            st.contacts.insert(
                                0,
                                Contact {
                                    node_id: next_id,
                                    name: "Summit-TDeck-7".to_string(),
                                    kind: NodeKind::Companion,
                                    favorite: false,
                                    saved: true,
                                    rssi_dbm: -57,
                                    snr_db: 8.5,
                                    hops: 0,
                                    last_heard: "Just now".to_string(),
                                    lat: Some(47.6062),
                                    lon: Some(-122.3321),
                                },
                            );
                        }
                    }
                    sync_contacts(&ui, &contacts_model, &state.borrow());
                    ui.set_transfer_status(SharedString::from(
                        "Exchange complete — Summit-TDeck-7 saved, your card sent back",
                    ));
                    ui.invoke_show_toast(
                        SharedString::from("Contact Exchange"),
                        SharedString::from("Saved Summit-TDeck-7"),
                        SharedString::from("success"),
                    );
                } else {
                    ui.set_transfer_status(SharedString::from("Contact declined"));
                    ui.invoke_show_toast(
                        SharedString::from("Contact Exchange"),
                        SharedString::from("Contact declined"),
                        SharedString::from("info"),
                    );
                }
            }
        });
    }
    // Simulated Transfer session pump: screen/mode entry, 60 s countdown,
    // the fake incoming contact, and the delayed send result.
    let xfer_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        let xfer_screen = xfer_screen.clone();
        let xfer_open_since = xfer_open_since.clone();
        let xfer_incoming_due = xfer_incoming_due.clone();
        let xfer_send_due = xfer_send_due.clone();
        let xfer_timed_out = xfer_timed_out.clone();
        xfer_timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let app = ui.get_active_app().to_string();
            if app != "transfer" {
                if xfer_open_since.borrow().is_some() {
                    *xfer_open_since.borrow_mut() = None;
                    *xfer_incoming_due.borrow_mut() = None;
                    *xfer_send_due.borrow_mut() = None;
                    xfer_screen.borrow_mut().0.clear();
                }
                return;
            }
            let mode = ui.get_transfer_mode().to_string();
            let entered = {
                let mut scr = xfer_screen.borrow_mut();
                let changed = scr.0 != app || scr.1 != mode;
                if changed {
                    *scr = (app.clone(), mode.clone());
                }
                changed
            };
            if entered {
                *xfer_open_since.borrow_mut() = Some(Instant::now());
                xfer_timed_out.set(false);
                if mode == "send" {
                    if ui.get_bt_on() {
                        ui.set_transfer_peers(sim_xfer_peers());
                        ui.set_transfer_status(SharedString::from(
                            "Nearby devices — tap Exchange to swap cards",
                        ));
                    } else {
                        ui.set_transfer_status(SharedString::from("Bluetooth is off"));
                    }
                    *xfer_incoming_due.borrow_mut() = None;
                } else if ui.get_bt_on() {
                    ui.set_transfer_status(SharedString::from(format!(
                        "Advertising as {} — waiting for a contact card",
                        ui.get_node_name()
                    )));
                    *xfer_incoming_due.borrow_mut() =
                        Some(Instant::now() + Duration::from_secs(4));
                } else {
                    ui.set_transfer_status(SharedString::from("Bluetooth is off"));
                    *xfer_incoming_due.borrow_mut() = None;
                }
            }
            if let Some(since) = *xfer_open_since.borrow() {
                let elapsed = since.elapsed().as_secs();
                if elapsed >= 60 {
                    if !xfer_timed_out.get() {
                        xfer_timed_out.set(true);
                        ui.set_transfer_countdown(0);
                        ui.set_transfer_status(SharedString::from(
                            "Timed out — flip Receive/Send to restart",
                        ));
                    }
                } else {
                    ui.set_transfer_countdown((60 - elapsed) as i32);
                }
            }
            if let Some(due) = *xfer_incoming_due.borrow() {
                if Instant::now() >= due
                    && !xfer_timed_out.get()
                    && !ui.get_transfer_incoming_open()
                {
                    *xfer_incoming_due.borrow_mut() = None;
                    ui.set_transfer_incoming_name(SharedString::from("Summit-TDeck-7"));
                    ui.set_transfer_incoming_detail(SharedString::from(
                        "Companion · key 9F3A… · position included",
                    ));
                    ui.set_transfer_incoming_open(true);
                    ui.set_transfer_status(SharedString::from("Incoming contact…"));
                }
            }
            if let Some((due, peer)) = xfer_send_due.borrow().clone() {
                if Instant::now() >= due {
                    *xfer_send_due.borrow_mut() = None;
                    // Mutual exchange: the peer saved our card and sent theirs
                    // back, so it lands in Contacts too (DM-ready both ways).
                    {
                        let mut st = state.borrow_mut();
                        if !st.contacts.iter().any(|c| c.name == peer) {
                            let next_id =
                                st.contacts.iter().map(|c| c.node_id).max().unwrap_or(500) + 1;
                            st.contacts.insert(
                                0,
                                Contact {
                                    node_id: next_id,
                                    name: peer.clone(),
                                    kind: NodeKind::Companion,
                                    favorite: false,
                                    saved: true,
                                    rssi_dbm: -55,
                                    snr_db: 8.0,
                                    hops: 0,
                                    last_heard: "Just now".to_string(),
                                    lat: None,
                                    lon: None,
                                },
                            );
                        }
                    }
                    sync_contacts(&ui, &contacts_model, &state.borrow());
                    ui.set_transfer_status(SharedString::from(format!(
                        "Exchange complete — {peer} saved your card and sent theirs"
                    )));
                    ui.invoke_show_toast(
                        SharedString::from("Contact Exchange"),
                        SharedString::from(format!("{peer} is in your Contacts")),
                        SharedString::from("success"),
                    );
                }
            }
        });
    }

    // Terminal app: Local Companion CLI & Remote Repeater Admin
    let term_lines: Rc<RefCell<Vec<SharedString>>> = Rc::new(RefCell::new(vec![
        SharedString::from("Metis Mesh OS CLI v0.1.0 (Local Companion)"),
        SharedString::from("Tap '+' for quick commands or type 'help'."),
    ]));
    ui.set_terminal_lines(ModelRc::new(VecModel::from(term_lines.borrow().clone())));
    {
        let ui_weak = ui.as_weak();
        let term_lines = term_lines.clone();
        ui.on_terminal_clear(move || {
            term_lines.borrow_mut().clear();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_terminal_lines(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let term_lines = term_lines.clone();
        let state = state.clone();
        ui.on_terminal_select_target(move |target_id| {
            // 0 = this T-Deck; anything else is a claimed device's node-id.
            let label = if target_id == 0 {
                "Local (Self)".to_string()
            } else {
                state
                    .borrow()
                    .contacts
                    .iter()
                    .find(|c| c.node_id as i32 == target_id)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| format!("Node-{target_id:08X}"))
            };
            let mut lines = term_lines.borrow_mut();
            lines.push(SharedString::from(format!("--- Connected to {label} ---")));
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_terminal_lines(ModelRc::new(VecModel::from(lines.clone())));
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let term_lines = term_lines.clone();
        ui.on_terminal_run_cmd(move |cmd| {
            let c = cmd.as_str().trim();
            let mut lines = term_lines.borrow_mut();
            lines.push(SharedString::from(format!("> {c}")));
            let target = ui_weak
                .upgrade()
                .map(|u| u.get_terminal_target().to_string())
                .unwrap_or_else(|| "Local (Self)".to_string());
            let reply: String = match c.to_lowercase().as_str() {
                "help" => "Commands: status, ver, neighbors, get radio, stats, clock, advert, reboot".into(),
                "ver" => format!("{target}: Metis Mesh OS v0.1.0 • ESP32-S3 • SX1262 TCXO"),
                "status" => format!("{target}: Batt 4.04V (84%) • Up 14h 22m • RSSI -82dBm • SNR +7.2dB"),
                "neighbors" => "3 direct: PineRidge (-55dBm), FolsomRpt (-68dBm), RosevilleNet (-72dBm)".into(),
                "get radio" => "910.525 MHz • BW 62.5 kHz • SF7 • CR5 • TX 22 dBm".into(),
                "stats" => "TX: 42 flood / 19 direct • RX: 186 flood / 34 direct • Airtime 4%".into(),
                "clock" => "2026-11-27 09:42:18 UTC-8 (GNSS locked)".into(),
                "advert" => format!("{target}: Node advert broadcast queued."),
                "reboot" => format!("{target}: Rebooting node…"),
                _ => format!("Unknown command '{c}'. Type 'help' or tap '+'."),
            };
            lines.push(SharedString::from(reply));
            if lines.len() > 60 {
                let drain = lines.len() - 60;
                lines.drain(0..drain);
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_terminal_lines(ModelRc::new(VecModel::from(lines.clone())));
            }
        });
    }

    // Spectrum Analyzer is now a standalone `.mapp` bundle (`market/apps/SPECTRUM.MAP`).

    // Discover app: continuous 1s countdown & 5s scan refresh
    sync_discovered_nodes(&ui, &state.borrow());
    sync_admin_claimed(&ui, &state.borrow());
    let discover_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_discover_scan_now(move || {
            let mut st = state.borrow_mut();
            st.discover_countdown = 15;
            if st.discovered_nodes.is_empty() {
                st.discovered_nodes = initial_discovered_nodes();
            }
            for (i, n) in st.discovered_nodes.iter_mut().enumerate() {
                n.seen_secs = (i as i32) % 3;
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_discovered_nodes(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_discover_add_contact(move |disc_id| {
            let mut st = state.borrow_mut();
            let found = st
                .discovered_nodes
                .iter()
                .find(|n| n.id == disc_id)
                .map(|n| (n.name.clone(), n.node_id, n.rssi_dbm, n.route.clone()));
            if let Some((name, node_id, rssi_dbm, route)) = found {
                if !st.contacts.iter().any(|c| c.name == name) {
                    st.contacts.push(Contact {
                        node_id,
                        name: name.clone(),
                        kind: if name.contains("Rpt") || name.contains("Relay") {
                            NodeKind::Repeater
                        } else {
                            NodeKind::Companion
                        },
                        favorite: false,
                        saved: true,
                        rssi_dbm: rssi_dbm as i16,
                        snr_db: 7.5,
                        hops: if route == "Direct" { 0 } else { 1 },
                        last_heard: "Just now".into(),
                        lat: Some(38.7521),
                        lon: Some(-121.2880),
                    });
                }
                if let Some(ui) = ui_weak.upgrade() {
                    sync_contacts(&ui, &contacts_model, &st);
                    sync_discovered_nodes(&ui, &st);
                }
                let msg = format!("Added {name} to Contacts");
                trigger_toast("Contact Saved", &msg, "success");
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_discover_toggle_favorite(move |disc_id| {
            let mut st = state.borrow_mut();
            let name = st
                .discovered_nodes
                .iter()
                .find(|n| n.id == disc_id)
                .map(|n| n.name.clone());
            if let Some(name) = name {
                if let Some(c) = st.contacts.iter_mut().find(|c| c.name == name) {
                    c.favorite = !c.favorite;
                    c.saved = true;
                    let fav = c.favorite;
                    if let Some(ui) = ui_weak.upgrade() {
                        sync_contacts(&ui, &contacts_model, &st);
                        sync_discovered_nodes(&ui, &st);
                    }
                    trigger_toast(
                        if fav { "Favorited" } else { "Unfavorited" },
                        &name,
                        "info",
                    );
                } else {
                    // Add then favorite
                    if let Some(n) = st.discovered_nodes.iter().find(|n| n.id == disc_id).cloned() {
                        st.contacts.push(Contact {
                            node_id: n.node_id,
                            name: n.name.clone(),
                            kind: if n.name.contains("Rpt") || n.name.contains("Relay") || n.name.contains("Net") {
                                NodeKind::Repeater
                            } else {
                                NodeKind::Companion
                            },
                            favorite: true,
                            saved: true,
                            rssi_dbm: n.rssi_dbm as i16,
                            snr_db: 7.5,
                            hops: if n.route == "Direct" { 0 } else { 1 },
                            last_heard: "Just now".into(),
                            lat: None,
                            lon: None,
                        });
                        if let Some(ui) = ui_weak.upgrade() {
                            sync_contacts(&ui, &contacts_model, &st);
                            sync_discovered_nodes(&ui, &st);
                        }
                        trigger_toast("Favorited", &n.name, "info");
                    }
                }
            }
        });
    }
    // Device Info overlay + Claim / Unclaim (Discover + Contacts)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_open_device_info(move |id| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                let from_discover = ui.get_active_app().as_str() == "discover";
                if fill_device_info_sim(&ui, &st, id, from_discover) {
                    st.device_info_node = Some(id);
                    ui.set_device_info_open(true);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_device_info_add(move || {
            let id = state.borrow().device_info_node;
            if let Some(id) = id {
                // Reuse discover-add path by synthesizing the same contact add.
                let mut st = state.borrow_mut();
                if let Some(n) = st.discovered_nodes.iter().find(|n| n.id == id).cloned() {
                    if !st.contacts.iter().any(|c| c.name == n.name) {
                        st.contacts.push(Contact {
                            node_id: n.node_id,
                            name: n.name.clone(),
                            kind: if n.name.contains("Rpt") || n.name.contains("Relay") || n.name.contains("Net") {
                                NodeKind::Repeater
                            } else {
                                NodeKind::Companion
                            },
                            favorite: false,
                            saved: true,
                            rssi_dbm: n.rssi_dbm as i16,
                            snr_db: 7.5,
                            hops: if n.route == "Direct" { 0 } else { 1 },
                            last_heard: "Just now".into(),
                            lat: None,
                            lon: None,
                        });
                    }
                    if let Some(ui) = ui_weak.upgrade() {
                        fill_device_info_sim(&ui, &st, id, true);
                        sync_contacts(&ui, &contacts_model, &st);
                        sync_discovered_nodes(&ui, &st);
                    }
                    trigger_toast("Contact Saved", &n.name, "success");
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        ui.on_device_info_toggle_favorite(move || {
            let id = state.borrow().device_info_node;
            if let Some(id) = id {
                let mut st = state.borrow_mut();
                let contact_id = st
                    .contacts
                    .iter()
                    .find(|c| c.node_id as i32 == id)
                    .map(|c| c.node_id as i32)
                    .or_else(|| {
                        st.discovered_nodes.iter().find(|n| n.id == id).and_then(|n| {
                            st.contacts.iter().find(|c| c.name == n.name).map(|c| c.node_id as i32)
                        })
                    });
                if let Some(cid) = contact_id {
                    if let Some(c) = st.contacts.iter_mut().find(|c| c.node_id as i32 == cid) {
                        c.favorite = !c.favorite;
                        c.saved = true;
                    }
                }
                if let Some(ui) = ui_weak.upgrade() {
                    fill_device_info_sim(&ui, &st, id, ui.get_device_info_from_discover());
                    sync_contacts(&ui, &contacts_model, &st);
                    sync_discovered_nodes(&ui, &st);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let entry_slot = entry_slot.clone();
        ui.on_device_info_claim(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_device_info_open(false);
                passphrase_ui::open(&ui, &entry_slot, Purpose::ClaimAdmin);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_device_info_unclaim(move || {
            let mut st = state.borrow_mut();
            if let Some(id) = st.device_info_node {
                let nid = st
                    .contacts
                    .iter()
                    .find(|c| c.node_id as i32 == id)
                    .map(|c| c.node_id as i32)
                    .or_else(|| {
                        st.discovered_nodes.iter().find(|n| n.id == id).and_then(|n| {
                            st.contacts.iter().find(|c| c.name == n.name).map(|c| c.node_id as i32)
                        })
                    });
                if let Some(nid) = nid {
                    st.claimed_passwords.remove(&nid);
                    let name = st
                        .contacts
                        .iter()
                        .find(|c| c.node_id as i32 == nid)
                        .map(|c| c.name.clone())
                        .unwrap_or_else(|| "node".into());
                    if let Some(ui) = ui_weak.upgrade() {
                        fill_device_info_sim(&ui, &st, id, ui.get_device_info_from_discover());
                        sync_contacts(&ui, &contacts_model, &st);
                        sync_discovered_nodes(&ui, &st);
                        sync_admin_claimed(&ui, &st);
                    }
                    trigger_toast("Unclaimed", &name, "info");
                }
            }
        });
    }
    // Admin app stubs (fake Refresh payloads)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_admin_select_claimed(move |id| {
            let mut st = state.borrow_mut();
            st.admin_target = Some(id);
            st.admin_logged_in = false;
            st.admin_is_admin = false;
            if let Some(ui) = ui_weak.upgrade() {
                if let Some(c) = st.contacts.iter().find(|c| c.node_id as i32 == id) {
                    ui.set_admin_target_name(SharedString::from(c.name.as_str()));
                    ui.set_admin_target_pubkey_short(SharedString::from(format!("{:08X}", c.node_id)));
                    ui.set_admin_has_saved_password(st.claimed_passwords.contains_key(&id));
                    ui.set_admin_session_status(SharedString::from("Idle"));
                    ui.set_admin_session_connected(false);
                    ui.set_admin_session_admin(false);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_connect_saved(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if let Some(id) = st.admin_target {
                    let saved = st.claimed_passwords.get(&id).cloned();
                    let fake = fake_repeater(&mut st, id).clone();
                    match saved {
                        Some(pw) if pw == fake.admin_password => {
                            st.admin_logged_in = true;
                            st.admin_is_admin = true;
                            ui.set_admin_session_status(SharedString::from("Logged in · admin"));
                            ui.set_admin_session_connected(true);
                            ui.set_admin_session_admin(true);
                            ui.set_admin_screen(2);
                            trigger_toast("Admin", "Logged in (sim)", "success");
                        }
                        Some(pw) if !fake.guest_password.is_empty() && pw == fake.guest_password => {
                            st.admin_logged_in = true;
                            st.admin_is_admin = false;
                            ui.set_admin_session_status(SharedString::from("Logged in · guest"));
                            ui.set_admin_session_connected(true);
                            ui.set_admin_session_admin(false);
                            ui.set_admin_screen(2);
                            trigger_toast("Admin", "Logged in as guest — read-only (sim)", "info");
                        }
                        Some(_) => {
                            ui.set_admin_session_status(SharedString::from("Failed — wrong password"));
                            trigger_toast("Admin", "Saved password rejected (sim)", "error");
                        }
                        None => {
                            ui.set_admin_session_status(SharedString::from("Failed — no password"));
                            trigger_toast("Admin", "No saved password", "error");
                        }
                    }
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_connect_blank(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                st.admin_logged_in = true;
                st.admin_is_admin = false;
                ui.set_admin_session_status(SharedString::from("Logged in · guest"));
                ui.set_admin_session_connected(true);
                ui.set_admin_session_admin(false);
                ui.set_admin_screen(2);
                trigger_toast("Admin", "Guest session — read-only (sim)", "info");
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let contacts_model = contacts_model.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_forget_password(move || {
            let mut st = state.borrow_mut();
            if let Some(id) = st.admin_target.take() {
                st.claimed_passwords.remove(&id);
                st.repeaters.remove(&id);
                st.admin_logged_in = false;
                st.admin_is_admin = false;
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_admin_screen(0);
                    ui.set_admin_session_connected(false);
                    ui.set_admin_session_admin(false);
                    ui.set_admin_session_status(SharedString::from("Idle"));
                    sync_admin_claimed(&ui, &st);
                    sync_contacts(&ui, &contacts_model, &st);
                    sync_discovered_nodes(&ui, &st);
                }
                trigger_toast("Admin", "Password forgotten", "info");
            }
        });
    }
    {
        let state = state.clone();
        ui.on_admin_open_section(move |s| {
            state.borrow_mut().admin_section = s;
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_refresh_section(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if !st.admin_logged_in {
                    trigger_toast("Admin", "Connect first", "warn");
                    return;
                }
                ui.set_admin_refresh_busy(true);
                let section = st.admin_section;
                sim_render_section(&ui, &mut st, section);
                if section == 8 {
                    sync_admin_claimed(&ui, &st);
                }
                ui.set_admin_refresh_busy(false);
                ui.set_admin_section_status(SharedString::from("Refreshed just now"));
                trigger_toast("Admin", "Refreshed (sim)", "info");
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_send_radio_cmd(move |cmd| {
            let cmd = cmd.as_str().trim().to_string();
            let lower = cmd.to_ascii_lowercase();
            if lower.contains("prv.key") || lower.starts_with("password") || lower.contains("guest.password") {
                trigger_toast("Admin", "Blocked in Advanced CLI — use Security (sim)", "error");
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if !st.admin_logged_in {
                    trigger_toast("Admin", "Connect first", "warn");
                    return;
                }
                let mutating = cmd.starts_with("set ")
                    || cmd.starts_with("setperm")
                    || cmd.starts_with("region ")
                    || cmd == "clock sync"
                    || cmd.starts_with("advert");
                if mutating && !st.admin_is_admin {
                    trigger_toast("Admin", "Guest session is read-only (sim)", "warn");
                    return;
                }
                let Some(id) = st.admin_target else { return };
                let section = st.admin_section;
                {
                    let f = fake_repeater(&mut st, id);
                    if let Some(v) = cmd.strip_prefix("set name ") {
                        f.name = v.trim().to_string();
                    } else if let Some(v) = cmd.strip_prefix("set owner.info ") {
                        f.owner = v.trim().to_string();
                    } else if let Some(v) = cmd.strip_prefix("set lat ") {
                        if let Ok(v) = v.trim().parse::<f32>() { f.lat = v; }
                    } else if let Some(v) = cmd.strip_prefix("set lon ") {
                        if let Ok(v) = v.trim().parse::<f32>() { f.lon = v; }
                    } else if let Some(v) = cmd.strip_prefix("set radio ") {
                        let parts: Vec<&str> = v.split(',').collect();
                        if parts.len() == 4 {
                            f.freq = parts[0].trim().to_string();
                            f.bw = parts[1].trim().to_string();
                            f.sf = parts[2].trim().to_string();
                            f.cr = parts[3].trim().to_string();
                        }
                    } else if let Some(v) = cmd.strip_prefix("set tx ") {
                        f.tx = v.trim().to_string();
                    } else if let Some(v) = cmd.strip_prefix("set repeat ") {
                        f.repeat = v.trim() == "on";
                    } else if let Some(v) = cmd.strip_prefix("set path.hash.mode ") {
                        if let Ok(v) = v.trim().parse::<i32>() { f.path_hash_mode = v.clamp(0, 2); }
                    } else if let Some(v) = cmd.strip_prefix("set flood.advert.interval ") {
                        f.flood_interval = v.trim().to_string();
                    } else if let Some(v) = cmd.strip_prefix("set advert.interval ") {
                        f.zero_interval = v.trim().to_string();
                    } else if cmd == "clock sync" {
                        f.clock = "2026-12-02 08:33:00".to_string();
                    } else if let Some(v) = cmd.strip_prefix("region put ") {
                        let name = v.trim().to_string();
                        if !f.regions.iter().any(|(n, _)| *n == name) {
                            f.regions.push((name, String::new()));
                        }
                    } else if let Some(v) = cmd.strip_prefix("region home ") {
                        f.home_region = v.trim().to_string();
                    } else if let Some(v) = cmd.strip_prefix("region remove ") {
                        let name = v.trim().to_string();
                        f.regions.retain(|(n, _)| *n != name);
                    } else if let Some(v) = cmd.strip_prefix("region allowf ") {
                        let name = v.trim().to_string();
                        if let Some(r) = f.regions.iter_mut().find(|(n, _)| *n == name) {
                            if !r.1.contains('F') { r.1.push('F'); }
                        }
                    } else if let Some(v) = cmd.strip_prefix("region denyf ") {
                        let name = v.trim().to_string();
                        if let Some(r) = f.regions.iter_mut().find(|(n, _)| *n == name) {
                            r.1 = r.1.replace('F', "");
                        }
                    }
                }
                if cmd == "region save" {
                    trigger_toast("Admin", "Regions saved (sim)", "success");
                } else if cmd == "advert" || cmd == "advert.zerohop" {
                    trigger_toast("Admin", "Advert sent (sim)", "success");
                } else {
                    trigger_toast("Repeater", &format!("{cmd} → OK (sim)"), "success");
                }
                sim_render_section(&ui, &mut st, section);
                if section == 8 {
                    sync_admin_claimed(&ui, &st);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_confirm_reboot(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                st.admin_logged_in = false;
                st.admin_is_admin = false;
                ui.set_admin_session_connected(false);
                ui.set_admin_session_admin(false);
                ui.set_admin_session_status(SharedString::from("Rebooting… reconnect shortly"));
                ui.set_admin_screen(1);
            }
            trigger_toast("Admin", "Repeater rebooting — session dropped (sim)", "warn");
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_setperm(move |cmd| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if !st.admin_is_admin {
                    trigger_toast("ACL", "Admin login required (sim)", "warn");
                    return;
                }
                let Some(id) = st.admin_target else { return };
                let parts: Vec<&str> = cmd.split_whitespace().collect();
                if parts.len() == 3 && parts[0] == "setperm" {
                    let (key, perm) = (parts[1].to_string(), parts[2].parse::<i32>().unwrap_or(1));
                    let f = fake_repeater(&mut st, id);
                    if perm == 0 {
                        f.acl.retain(|a| a.key != key);
                    } else if let Some(a) = f.acl.iter_mut().find(|a| a.key == key) {
                        a.perm = perm;
                    } else {
                        f.acl.push(FakeAcl { name: format!("{}…", &key[..key.len().min(8)]), key, perm });
                    }
                }
                sim_render_section(&ui, &mut st, 5);
                trigger_toast("ACL", "Access list updated (sim)", "success");
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_copy_pubkey(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let st = state.borrow();
                let id = st.admin_target.unwrap_or(0);
                let prev = ui.get_admin_device_text();
                let line = format!("Pubkey:\n{id:08X}00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDD");
                ui.set_admin_device_text(SharedString::from(
                    if prev.is_empty() { line.clone() } else { format!("{prev}\n{line}") }.as_str(),
                ));
            }
            trigger_toast("Admin", "Public key shown", "success");
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_set_position(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if !st.admin_is_admin {
                    trigger_toast("Admin", "Guest session is read-only (sim)", "warn");
                    return;
                }
                let (lat, lon) = (st.map_lat as f32, st.map_lon as f32);
                if let Some(id) = st.admin_target {
                    let f = fake_repeater(&mut st, id);
                    f.lat = lat;
                    f.lon = lon;
                }
                sim_render_section(&ui, &mut st, 10);
                ui.set_admin_screen(10);
            }
            trigger_toast("Admin", "Position set from GPS (sim)", "success");
        });
    }
    {
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_path_direct(move |on| {
            trigger_toast(
                "Admin",
                if on { "Using Direct path (sim)" } else { "Using Flood (sim)" },
                "info",
            );
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_apply_position(move |lat, lon| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if !st.admin_is_admin {
                    trigger_toast("Admin", "Guest session is read-only (sim)", "warn");
                    return;
                }
                if let (Some(id), Ok(la), Ok(lo)) = (
                    st.admin_target,
                    lat.as_str().parse::<f32>(),
                    lon.as_str().parse::<f32>(),
                ) {
                    let f = fake_repeater(&mut st, id);
                    f.lat = la;
                    f.lon = lo;
                    sim_render_section(&ui, &mut st, 10);
                    trigger_toast("Admin", "Position applied (sim)", "success");
                } else {
                    trigger_toast("Admin", "Invalid position (sim)", "error");
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_apply_radio(move |freq, bw, sf, cr, tx, repeat| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if !st.admin_is_admin {
                    trigger_toast("Admin", "Guest session is read-only (sim)", "warn");
                    return;
                }
                if let Some(id) = st.admin_target {
                    let f = fake_repeater(&mut st, id);
                    f.freq = freq.to_string();
                    f.bw = bw.to_string();
                    f.sf = sf.to_string();
                    f.cr = cr.to_string();
                    f.tx = tx.to_string();
                    f.repeat = repeat;
                }
                ui.set_admin_radio_reboot_needed(true);
                sim_render_section(&ui, &mut st, 6);
                trigger_toast("Admin", "Radio saved — reboot to apply (sim)", "success");
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_apply_preset(move |name| {
            if let Some(ui) = ui_weak.upgrade() {
                if let Some(p) = metis_mesh_core::meshcore::community_presets()
                    .into_iter()
                    .find(|p| p.name == name.as_str())
                {
                    ui.set_admin_radio_freq_draft(SharedString::from(p.freq_mhz));
                    ui.set_admin_radio_bw_draft(SharedString::from(p.bw_khz));
                    ui.set_admin_radio_sf_draft(SharedString::from(p.sf_val));
                    ui.set_admin_radio_cr_draft(SharedString::from(p.cr_val));
                    ui.set_admin_radio_tx_draft(SharedString::from(p.tx_dbm_str));
                    ui.set_admin_section_status(SharedString::from("Preset loaded — tap Apply radio"));
                }
            }
            trigger_toast("Admin", "Preset loaded (sim)", "info");
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_change_admin_password(move |pw| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if !st.admin_is_admin {
                    trigger_toast("Admin", "Admin login required (sim)", "warn");
                    return;
                }
                if let Some(id) = st.admin_target {
                    fake_repeater(&mut st, id).admin_password = pw.to_string();
                    // Verified re-login updates the saved claim password.
                    st.claimed_passwords.insert(id, pw.to_string());
                    ui.set_admin_password_verify_failed(false);
                    trigger_toast("Admin", "Admin password changed and saved (sim)", "success");
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_change_guest_password(move |pw| {
            if ui_weak.upgrade().is_some() {
                let mut st = state.borrow_mut();
                if !st.admin_is_admin {
                    trigger_toast("Admin", "Admin login required (sim)", "warn");
                    return;
                }
                if let Some(id) = st.admin_target {
                    fake_repeater(&mut st, id).guest_password = pw.to_string();
                }
                trigger_toast("Admin", "Guest password updated (sim)", "success");
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_confirm_save_password(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if let Some(id) = st.admin_target {
                    let pw = fake_repeater(&mut st, id).admin_password.clone();
                    st.claimed_passwords.insert(id, pw);
                    ui.set_admin_password_verify_failed(false);
                    trigger_toast("Admin", "New password saved (sim)", "success");
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_neighbor_remove(move |prefix| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if !st.admin_is_admin {
                    trigger_toast("Admin", "Admin login required (sim)", "warn");
                    return;
                }
                if let Some(id) = st.admin_target {
                    fake_repeater(&mut st, id)
                        .neighbors
                        .retain(|n| !n.prefix.starts_with(prefix.as_str()));
                }
                sim_render_section(&ui, &mut st, 4);
                trigger_toast("Admin", "Neighbor removed (sim)", "success");
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let trigger_toast = trigger_toast.clone();
        ui.on_admin_discover_neighbors(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if let Some(id) = st.admin_target {
                    let f = fake_repeater(&mut st, id);
                    if f.neighbors.len() < 6 {
                        let n = f.neighbors.len() + 1;
                        f.neighbors.push(FakeNeighbor {
                            name: format!("Relay-{n}"),
                            prefix: format!("C0FFEE{n:02X}00112233"),
                            detail: "just now · SNR 6.1 dB".into(),
                        });
                    }
                }
                sim_render_section(&ui, &mut st, 4);
                trigger_toast("Admin", "Neighbor discovery sent (sim)", "success");
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        discover_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_active_app().as_str() != "discover" {
                    return;
                }
                let mut st = state.borrow_mut();
                st.discover_countdown -= 1;
                if st.discover_countdown <= 0 {
                    st.discover_countdown = 5;
                    let tick = st.tick as i32;
                    for (i, n) in st.discovered_nodes.iter_mut().enumerate() {
                        let delta = ((tick + i as i32) % 3) - 1; // -1, 0, +1 dBm jitter
                        n.rssi_dbm = (n.rssi_dbm + delta).clamp(-115, -48);
                        n.seen_secs = (i as i32) % 3;
                    }
                } else {
                    for n in st.discovered_nodes.iter_mut() {
                        n.seen_secs += 1;
                    }
                }
                sync_discovered_nodes(&ui, &st);
            }
        });
    }

    // Signal & Traffic app: Probe Now handler
    {
        let ui_weak = ui.as_weak();
        let trigger_toast = trigger_toast.clone();
        ui.on_probe_signal_now(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let sf = ui.get_traffic_sent_flood() + 1;
                let rf = ui.get_traffic_recv_flood() + 2;
                let rssi = ui.get_rssi_dbm();
                let heard = ui.get_nodes_heard();
                ui.set_traffic_sent_flood(sf);
                ui.set_traffic_recv_flood(rf);
                let bars = if rssi >= -85 { 5 } else if rssi >= -95 { 4 } else if rssi >= -105 { 3 } else if rssi >= -115 { 2 } else { 1 };
                ui.set_signal_bars(bars);
                let msg = format!("Heard {heard} nodes • RSSI {rssi} dBm ({bars}/5 bars)");
                trigger_toast("📡 Signal Probe Complete", &msg, "success");
            }
        });
    }

    // Channel / DM Settings overlay actions
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_conv_action(move |conv_id, action| {
            let mut st = state.borrow_mut();
            let act = action.as_str();
            if act == "mark_read" {
                if let Some(c) = st.conversations.iter_mut().find(|c| c.id as i32 == conv_id) {
                    c.unread = 0;
                }
            } else if act == "delete_history" {
                st.messages.retain(|m| m.conversation_id as i32 != conv_id);
            } else if let Some(scope) = act.strip_prefix("scope:") {
                if let Some(c) = st.conversations.iter_mut().find(|c| c.id as i32 == conv_id) {
                    c.region_scope = scope.to_string();
                }
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_open_conversation_scope(SharedString::from(scope));
                }
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_conversations(&ui, &st);
                sync_open_thread(&ui, &st);
            }
        });
    }

    // SD Files app: initial sync + explorer navigation, rename, and delete
    sync_sd_files(&ui, &state.borrow());
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_sd_open_explorer(move |path| {
            let mut st = state.borrow_mut();
            let raw = path.as_str();
            let (vol, sub) = if let Some(rest) = raw.strip_prefix("/flash") {
                (StorageVolume::Flash, rest.trim_matches('/'))
            } else {
                (StorageVolume::Sd, raw.trim_start_matches("/sd").trim_matches('/'))
            };
            st.sd_cur_volume = vol;
            if sub.is_empty() {
                st.sd_cur_dir = None;
            } else {
                st.sd_cur_dir = st
                    .sd_nodes
                    .iter()
                    .find(|n| n.volume == vol && n.is_dir && n.parent_id.is_none() && n.name == sub)
                    .map(|n| n.id);
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_sd_files(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_sd_navigate_up(move || {
            let mut st = state.borrow_mut();
            if let Some(cur_id) = st.sd_cur_dir {
                st.sd_cur_dir = st.sd_nodes.iter().find(|n| n.id == cur_id).and_then(|n| n.parent_id);
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_sd_files(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_sd_open_dir(move |dir_id| {
            let mut st = state.borrow_mut();
            if st.sd_nodes.iter().any(|n| n.id == dir_id && n.is_dir) {
                st.sd_cur_dir = Some(dir_id);
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_sd_files(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_sd_rename_entry(move |entry_id, new_name| {
            let trimmed = new_name.as_str().trim();
            if trimmed.is_empty() {
                return;
            }
            let mut st = state.borrow_mut();
            if let Some(node) = st.sd_nodes.iter_mut().find(|n| n.id == entry_id) {
                node.name = trimmed.to_string();
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_sd_files(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_sd_delete_entry(move |entry_id| {
            let mut st = state.borrow_mut();
            // Collect entry and all descendants so deleting a folder removes its children.
            let mut to_remove = vec![entry_id];
            let mut idx = 0;
            while idx < to_remove.len() {
                let pid = to_remove[idx];
                idx += 1;
                for n in &st.sd_nodes {
                    if n.parent_id == Some(pid) && !to_remove.contains(&n.id) {
                        to_remove.push(n.id);
                    }
                }
            }
            st.sd_nodes.retain(|n| !to_remove.contains(&n.id));
            if let Some(ui) = ui_weak.upgrade() {
                sync_sd_files(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_sd_format_card(move || {
            let mut st = state.borrow_mut();
            // Wipe all SD entries and initialize clean FAT32 Metis folder structure.
            st.sd_nodes.retain(|n| n.volume != StorageVolume::Sd);
            st.sd_nodes.extend([
                SimSdNode { id: 1, volume: StorageVolume::Sd, parent_id: None, name: "maps".into(), is_dir: true, size_kb: 0 },
                SimSdNode { id: 2, volume: StorageVolume::Sd, parent_id: None, name: "BACKUPS".into(), is_dir: true, size_kb: 0 },
                SimSdNode { id: 3, volume: StorageVolume::Sd, parent_id: None, name: "DATA".into(), is_dir: true, size_kb: 0 },
                SimSdNode { id: 4, volume: StorageVolume::Sd, parent_id: None, name: "wallpapers".into(), is_dir: true, size_kb: 0 },
            ]);
            if st.sd_cur_volume == StorageVolume::Sd {
                st.sd_cur_dir = None;
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_sd_needs_format(false);
                ui.set_sd_card_mounted(true);
                sync_sd_files(&ui, &st);
            }
        });
    }

    // Fuzzy search for Contacts on Map overlay
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_tz_matches(|haystack, query| {
            fuzzy_matches(&haystack, &query)
        });

        ui.on_filter_map_contacts(move |query| {
            let st = state.borrow();
            let q = query.as_str();
            let gps_contacts: Vec<ContactItem> = st
                .contacts
                .iter()
                .filter(|c| c.lat.is_some() && c.lon.is_some() && fuzzy_matches(&c.name, q))
                .map(|c| to_contact_item(c, contact_claimed(&st, c.node_id as i32)))
                .collect();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_map_contacts(ModelRc::new(VecModel::from(gps_contacts)));
            }
        });
    }

    // Tapping a contact opens (or creates) its DM thread
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_open_contact_dm(move |node_id| {
            let mut st = state.borrow_mut();
            let existing_id = st
                .conversations
                .iter()
                .find(|c| c.kind == ConversationKind::Dm && c.node_id as i32 == node_id)
                .map(|c| c.id as i32);

            let conv_id = if let Some(id) = existing_id {
                id
            } else {
                let contact_name = st
                    .contacts
                    .iter()
                    .find(|c| c.node_id as i32 == node_id)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| format!("Node-{node_id}"));
                let new_id = 50 + st.conversations.len() as u32;
                st.conversations.insert(
                    0,
                    Conversation {
                        id: new_id,
                        node_id: node_id as u32,
                        title: contact_name,
                        kind: ConversationKind::Dm,
                        region_scope: String::new(),
                        last_preview: "Direct thread started".to_string(),
                        last_time: "Now".to_string(),
                        unread: 0,
                        has_mention: false,
                    },
                );
                new_id as i32
            };

            st.open_conv_id = conv_id;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_chat_tab(1);
                ui.set_active_app("chat".into());
                sync_conversations(&ui, &st);
                sync_open_thread(&ui, &st);
            }
        });
    }

    // Live simulated MeshCore telemetry & in-place contact RSSI updates (zero scroll-jump)
    let timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let spark_model = spark_model.clone();
        let contacts_model = contacts_model.clone();

        timer.start(TimerMode::Repeated, Duration::from_millis(2200), move || {
            let mut st = state.borrow_mut();
            st.tick = st.tick.wrapping_add(1);
            let t = st.tick;

            // Shift sparkline in-place
            let len = spark_model.row_count();
            if len > 1 {
                for i in 0..(len - 1) {
                    if let Some(next) = spark_model.row_data(i + 1) {
                        spark_model.set_row_data(i, next);
                    }
                }
                let rx = 20 + ((t * 37) % 75) as i32;
                let tx = 8 + ((t * 19) % 35) as i32;
                spark_model.set_row_data(len - 1, SparkBar { rx, tx });
            }

            // Demonstrate zero-scroll-jump in-place row update on Contacts
            if contacts_model.row_count() > 0 {
                let row_idx = (t as usize) % contacts_model.row_count();
                if let Some(mut item) = contacts_model.row_data(row_idx) {
                    item.rssi = -76 - ((t * 7) % 24) as i32;
                    item.last_heard = SharedString::from("Just now");
                    contacts_model.set_row_data(row_idx, item);
                }
            }

            if let Some(ui) = ui_weak.upgrade() {
                let rssi = -78 - ((t * 5) % 18) as i32;
                let snr = 4.0 + ((t * 3) % 8) as f32 * 0.8;
                ui.set_rssi_dbm(rssi);
                ui.set_snr_str(SharedString::from(format!("{:+.1} dB", snr)));
                ui.set_snr_pct((50 + ((t * 11) % 45)) as i32);
                ui.set_packets_heard(142 + (t * 3) as i32);

                // Periodically simulate an incoming RX to update the Lock Screen toast card
                if t % 5 == 0 {
                    let is_dm = (t / 5) % 2 == 1;
                    let target_id = if is_dm { 10 } else { 1 };
                    if let Some(conv) = st.conversations.iter_mut().find(|c| c.id == target_id) {
                        conv.unread = conv.unread.saturating_add(1);
                        let (sender, body) = if is_dm {
                            ("PineRidge", "On ridge now, 5/5 copy via SummitR1.")
                        } else {
                            ("SummitR1", "Repeater telemetry green: 4.12V, +10.2dB SNR.")
                        };
                        conv.last_preview = format!("{sender}: {body}");
                        ui.set_latest_rx_source(SharedString::from(conv.title.as_str()));
                        ui.set_latest_rx_sender(SharedString::from(sender));
                        ui.set_latest_rx_body(SharedString::from(body));
                        ui.set_latest_rx_count(conv.unread as i32);
                        ui.set_latest_rx_is_dm(is_dm);
                    }
                    sync_conversations(&ui, &st);
                }
            }
        });
    }

    println!("Metis Mesh OS Simulator running (320x240 logical @ 2.5x scale).");
    println!("  • Swipe up = Unlock  |  Hold Enter/Space 3s = Trackball Unlock  |  Esc = Back/Home");
    ui.run()?;
    Ok(())
}
