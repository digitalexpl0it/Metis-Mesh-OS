mod tiles;

use std::cell::RefCell;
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
use metis_mesh_ui::{
    AppShortcut, ContactItem, ConversationItem, MessageItem, MetisMeshWindow, RxHeardEntry,
    SdEntry, SparkBar,
};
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
        SimSdNode { id: 101, volume: StorageVolume::Flash, parent_id: None, name: "metis".into(), is_dir: true, size_kb: 0 },
        SimSdNode { id: 102, volume: StorageVolume::Flash, parent_id: None, name: "backups".into(), is_dir: true, size_kb: 0 },
        SimSdNode { id: 103, volume: StorageVolume::Flash, parent_id: None, name: "firmware.bin".into(), is_dir: false, size_kb: 3_480 },
        SimSdNode { id: 110, volume: StorageVolume::Flash, parent_id: Some(101), name: "contacts.db".into(), is_dir: false, size_kb: 48 },
        SimSdNode { id: 111, volume: StorageVolume::Flash, parent_id: Some(101), name: "messages.log".into(), is_dir: false, size_kb: 320 },
        SimSdNode { id: 112, volume: StorageVolume::Flash, parent_id: Some(101), name: "settings.toml".into(), is_dir: false, size_kb: 12 },
        SimSdNode { id: 113, volume: StorageVolume::Flash, parent_id: Some(101), name: "identity.key".into(), is_dir: false, size_kb: 4 },
        SimSdNode { id: 120, volume: StorageVolume::Flash, parent_id: Some(102), name: "auto-backup.bin".into(), is_dir: false, size_kb: 96 },
        // microSD (/sd)
        SimSdNode { id: 1, volume: StorageVolume::Sd, parent_id: None, name: "maps".into(), is_dir: true, size_kb: 0 },
        SimSdNode { id: 2, volume: StorageVolume::Sd, parent_id: None, name: "backups".into(), is_dir: true, size_kb: 0 },
        SimSdNode { id: 3, volume: StorageVolume::Sd, parent_id: None, name: "metis".into(), is_dir: true, size_kb: 0 },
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

struct SimState {
    conversations: Vec<Conversation>,
    messages: Vec<ChatMessage>,
    contacts: Vec<Contact>,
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
    ConversationItem {
        id: c.id as i32,
        node_id: c.node_id as i32,
        title: SharedString::from(c.title.as_str()),
        avatar: SharedString::from(avatar_glyph(&c.title)),
        accent: rgb_to_color(accent_rgb(c.node_id)),
        is_dm: c.kind == ConversationKind::Dm,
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

fn to_msg_item(m: &ChatMessage, saved_contacts: &[Contact], use_24h: bool) -> MessageItem {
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

    MessageItem {
        id: m.id as i32,
        sender_name: SharedString::from(m.sender_name.as_str()),
        avatar: SharedString::from(avatar_glyph(&m.sender_name)),
        accent: rgb_to_color(accent_rgb(m.sender_node_id)),
        body: SharedString::from(display_body.as_str()),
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
        gps_label: SharedString::from(gps_label),
        gps_lat,
        gps_lon,
        reaction: SharedString::from(m.reaction.as_str()),
    }
}

fn to_contact_item(c: &Contact) -> ContactItem {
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
        rssi: c.rssi_dbm as i32,
        snr: SharedString::from(format!("{:+.1}dB", c.snr_db)),
        hops: c.hops as i32,
        last_heard: SharedString::from(c.last_heard.as_str()),
        has_gps: c.lat.is_some() && c.lon.is_some(),
        lat: c.lat.unwrap_or(0.0) as f32,
        lon: c.lon.unwrap_or(0.0) as f32,
    }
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
            label: "Transfer".into(),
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

        let msgs: Vec<MessageItem> = state
            .messages
            .iter()
            .filter(|m| m.conversation_id == conv.id)
            .map(|m| to_msg_item(m, &state.contacts, state.use_24h))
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

    let filtered: Vec<ContactItem> = matched.into_iter().map(to_contact_item).collect();
    contacts_model.set_vec(filtered);
    let gps_contacts: Vec<ContactItem> = state
        .contacts
        .iter()
        .filter(|c| c.lat.is_some() && c.lon.is_some())
        .map(to_contact_item)
        .collect();
    ui.set_map_contacts(ModelRc::new(VecModel::from(gps_contacts)));
    ui.set_total_contacts(state.contacts.len() as i32);
    ui.set_favorites_count(state.contacts.iter().filter(|c| c.favorite).count() as i32);
    let blocked: Vec<SharedString> = state.blocked_users.iter().map(|s| SharedString::from(s.as_str())).collect();
    ui.set_blocked_users(ModelRc::new(VecModel::from(blocked)));
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Default to 2.5x scale on desktop so 320x240 renders as a crisp 800x600 window
    if std::env::var_os("SLINT_SCALE_FACTOR").is_none() {
        std::env::set_var("SLINT_SCALE_FACTOR", "2.5");
    }

    let ui = MetisMeshWindow::new()?;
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
    ui.set_battery_line_path(SharedString::from(battery_line));
    ui.set_battery_awake_cycles(battery_stats.awake_cycles as i32);
    ui.set_battery_screen_on_pct(i32::from(battery_stats.screen_on_pct));
    ui.set_battery_sleep_pct(i32::from(battery_stats.sleep_pct));

    let state = Rc::new(RefCell::new(SimState {
        conversations: initial_conversations(),
        messages: initial_messages(),
        contacts: initial_contacts(),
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
        kb_mode: KeyboardBacklightMode::Auto,
        contact_cat_filter: 0,
        contact_sort: 0,
        contact_search: String::new(),
        use_24h: false,
        blocked_users: Vec::new(),
        map_lat: 38.7521,
        map_lon: -121.2880,
        next_msg_id: 100,
        tick: 0,
    }));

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

fn refresh_map(ui: &MetisMeshWindow, lat: f64, lon: f64) {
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
}

    // Wi-Fi gated offline map tile download to SD card (.pack)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_download_map_tiles(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_wifi_on() {
                    let st = state.borrow();
                    refresh_map(&ui, st.map_lat, st.map_lon);
                } else {
                    ui.set_map_tile_status(SharedString::from("Wi-Fi OFF — cannot download tiles"));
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

    // System: Factory Reset, Export/Import SD Backups
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_factory_reset_requested(move || {
            let mut st = state.borrow_mut();
            st.conversations.clear();
            st.contacts.clear();
            st.messages.clear();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_channels(ModelRc::new(VecModel::from(Vec::<ConversationItem>::new())));
                ui.set_dms(ModelRc::new(VecModel::from(Vec::<ConversationItem>::new())));
                ui.set_contacts(ModelRc::new(VecModel::from(Vec::<ContactItem>::new())));
                ui.set_messages(ModelRc::new(VecModel::from(Vec::<MessageItem>::new())));
                ui.set_unread_channels(0);
                ui.set_unread_dms(0);
                ui.set_unread_mentions(0);
                ui.set_battery_saver(false);
                ui.set_battery_cal_ref_pct(0);
            }
        });
        ui.on_export_backup_sd(|| {
            // Device firmware will serialize settings/contacts/chats to /sd/backups/metis-backup.bin
        });
        ui.on_import_backup_sd(|| {
            // Device firmware will restore settings/contacts/chats from /sd/backups/metis-backup.bin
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
                SimSdNode { id: 2, volume: StorageVolume::Sd, parent_id: None, name: "backups".into(), is_dir: true, size_kb: 0 },
                SimSdNode { id: 3, volume: StorageVolume::Sd, parent_id: None, name: "metis".into(), is_dir: true, size_kb: 0 },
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
                .map(to_contact_item)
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

    // 3-second Trackball Hold-to-Unlock countdown (hold Enter or Space in simulator)
    let hold_start: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
    let hold_timer = Rc::new(Timer::default());
    {
        let ui_weak = ui.as_weak();
        let hold_start = hold_start.clone();
        let hold_timer_cb = hold_timer.clone();
        ui.on_trackball_hold_start(move || {
            *hold_start.borrow_mut() = Some(Instant::now());
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_unlock_holding(true);
                ui.set_unlock_secs_left(3);
                ui.set_unlock_progress(0.0);
            }
            let ui_weak_t = ui_weak.clone();
            let hold_start_t = hold_start.clone();
            let hold_timer_inner = hold_timer_cb.clone();
            hold_timer_cb.start(TimerMode::Repeated, Duration::from_millis(50), move || {
                let Some(started) = *hold_start_t.borrow() else {
                    hold_timer_inner.stop();
                    return;
                };
                let elapsed = started.elapsed().as_secs_f32();
                let progress = (elapsed / 3.0).clamp(0.0, 1.0);
                let secs_left = (3.0 - elapsed).ceil().max(1.0) as i32;
                if let Some(ui) = ui_weak_t.upgrade() {
                    if elapsed >= 3.0 {
                        *hold_start_t.borrow_mut() = None;
                        hold_timer_inner.stop();
                        ui.set_unlock_holding(false);
                        ui.set_unlock_progress(0.0);
                        ui.set_locked(false);
                    } else {
                        ui.set_unlock_secs_left(secs_left);
                        ui.set_unlock_progress(progress);
                    }
                }
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let hold_start = hold_start.clone();
        let hold_timer = hold_timer.clone();
        ui.on_trackball_hold_end(move || {
            *hold_start.borrow_mut() = None;
            hold_timer.stop();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_unlock_holding(false);
                ui.set_unlock_progress(0.0);
            }
        });
    }

    println!("Metis Mesh OS Simulator running (320x240 logical @ 2.5x scale).");
    println!("  • Swipe up = Unlock  |  Hold Enter/Space 3s = Trackball Unlock  |  Esc = Back/Home");
    ui.run()?;
    Ok(())
}
