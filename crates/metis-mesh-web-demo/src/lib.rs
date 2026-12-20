//! Browser Try-demo: Slint WASM shell with in-memory demo data and a fake Market.
//! Refreshing the page resets everything (no localStorage / filesystem).

mod demo_themes;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use std::time::Duration;
// std::time::Instant::now() aborts on wasm32-unknown-unknown; web-time uses performance.now().
#[cfg(target_arch = "wasm32")]
use web_time::Instant;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

use metis_mesh_core::avatar::{accent_rgb, avatar_glyph, display_label};
use metis_mesh_core::battery::{compute_stats, graph_path};
use metis_mesh_core::demo::{
    initial_battery_history, initial_contacts, initial_conversations, initial_messages,
    initial_telemetry,
};
use metis_mesh_core::models::{
    ChatMessage, Contact, Conversation, ConversationKind, KeyboardBacklightMode, NodeKind,
};
use metis_mesh_core::parser::{format_coords, parse_message, strip_share_links};
use metis_mesh_core::settings::Settings;
use metis_mesh_ui::rf_doctor_demo::{self, RfDoctorDemo};
use metis_mesh_ui::settings_bridge::{apply_settings, read_settings};
use metis_mesh_ui::{
    AppShortcut, ComposerRun, ContactItem, ConversationItem, MarketAppItem, MessageItem,
    MetisMeshWindow, RxHeardEntry, SdEntry, SparkBar,
};
use slint::{Color, ComponentHandle, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

/// Signed Market build of RF Doctor; runs in the VM against a simulated radio.
const RF_MAP: &[u8] = include_bytes!("../../../market/apps/RF.MAP");

const LOCAL_NODE_NAME: &str = "Metis";
const MAX_PINNED_APPS: usize = 8;
const BATTERY_GRAPH_W: f32 = 244.0;
const BATTERY_GRAPH_H: f32 = 72.0;
const FLASH_TOTAL_KB: u64 = 16 * 1024;
const SD_TOTAL_KB: u64 = 32 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum StorageVolume {
    Flash,
    Sd,
}

struct DemoSdNode {
    id: i32,
    volume: StorageVolume,
    parent_id: Option<i32>,
    name: String,
    is_dir: bool,
    size_kb: u64,
}

struct DemoState {
    conversations: Vec<Conversation>,
    messages: Vec<ChatMessage>,
    contacts: Vec<Contact>,
    sd_nodes: Vec<DemoSdNode>,
    sd_cur_volume: StorageVolume,
    sd_cur_dir: Option<i32>,
    pinned_ids: Vec<String>,
    open_conv_id: i32,
    kb_mode: KeyboardBacklightMode,
    use_24h: bool,
    contact_cat_filter: i32,
    contact_sort: i32,
    contact_search: String,
    next_msg_id: u32,
    /// Catalog rows shown under Available Online (fake Market).
    market_online: Vec<MarketAppItem>,
    market_installed: Vec<MarketAppItem>,
    public_channel_visible: bool,
    channel_secrets: HashMap<u32, String>,
}

fn rgb_to_color(rgb: u32) -> Color {
    Color::from_rgb_u8(
        ((rgb >> 16) & 0xFF) as u8,
        ((rgb >> 8) & 0xFF) as u8,
        (rgb & 0xFF) as u8,
    )
}

fn format_list_timestamp(raw: &str, use_24h: bool) -> String {
    let mut parts = raw.split(':');
    if let (Some(h_str), Some(m_str)) = (parts.next(), parts.next()) {
        if let (Ok(h), Ok(m)) = (h_str.trim().parse::<u32>(), m_str.trim().parse::<u32>()) {
            if use_24h {
                return format!("{:02}:{:02}", h % 24, m % 60);
            }
            let (h12, suffix) = match h % 24 {
                0 => (12, "AM"),
                1..=11 => (h % 24, "AM"),
                12 => (12, "PM"),
                _ => ((h % 24) - 12, "PM"),
            };
            return format!("{}:{:02} {}", h12, m % 60, suffix);
        }
    }
    raw.to_string()
}

fn format_bubble_timestamp(raw: &str, use_24h: bool) -> String {
    let list = format_list_timestamp(raw, use_24h);
    format!("Nov 24, 2026 {list}")
}

fn format_size_kb(kb: u64) -> String {
    if kb >= 1024 * 1024 {
        format!("{:.1} GB", kb as f64 / (1024.0 * 1024.0))
    } else if kb >= 1024 {
        format!("{:.1} MB", kb as f64 / 1024.0)
    } else if kb == 0 {
        String::new()
    } else {
        format!("{kb} KB")
    }
}

fn initial_sd_nodes() -> Vec<DemoSdNode> {
    vec![
        DemoSdNode {
            id: 101,
            volume: StorageVolume::Flash,
            parent_id: None,
            name: "DATA".into(),
            is_dir: true,
            size_kb: 0,
        },
        DemoSdNode {
            id: 102,
            volume: StorageVolume::Flash,
            parent_id: None,
            name: "BACKUPS".into(),
            is_dir: true,
            size_kb: 0,
        },
        DemoSdNode {
            id: 110,
            volume: StorageVolume::Flash,
            parent_id: Some(101),
            name: "BATTA.LOG".into(),
            is_dir: false,
            size_kb: 8,
        },
        DemoSdNode {
            id: 1,
            volume: StorageVolume::Sd,
            parent_id: None,
            name: "maps".into(),
            is_dir: true,
            size_kb: 0,
        },
        DemoSdNode {
            id: 2,
            volume: StorageVolume::Sd,
            parent_id: None,
            name: "BACKUPS".into(),
            is_dir: true,
            size_kb: 0,
        },
        DemoSdNode {
            id: 10,
            volume: StorageVolume::Sd,
            parent_id: Some(1),
            name: "us-west-z14.pack".into(),
            is_dir: false,
            size_kb: 2_621_440,
        },
        DemoSdNode {
            id: 20,
            volume: StorageVolume::Sd,
            parent_id: Some(2),
            name: "metis-backup.bin".into(),
            is_dir: false,
            size_kb: 128,
        },
    ]
}

fn seed_market_catalog() -> Vec<MarketAppItem> {
    vec![
        MarketAppItem {
            id: SharedString::from("gps"),
            name: SharedString::from("GPS"),
            version: SharedString::from("1.2.0"),
            author: SharedString::from("Metis"),
            description: SharedString::from("Skyplot + fix status (demo stub)."),
            icon: SharedString::from("✦"),
            storage: SharedString::from("flash"),
            size_label: SharedString::from("48 KB"),
            installed: false,
            can_move: false,
            needs: SharedString::new(),
        },
        MarketAppItem {
            id: SharedString::from("spectrum"),
            name: SharedString::from("Spectrum"),
            version: SharedString::from("1.0.1"),
            author: SharedString::from("Metis"),
            description: SharedString::from("RF spectrum view (demo stub)."),
            icon: SharedString::from("≋"),
            storage: SharedString::from("flash"),
            size_label: SharedString::from("64 KB"),
            installed: false,
            can_move: false,
            needs: SharedString::new(),
        },
        MarketAppItem {
            id: SharedString::from(rf_doctor_demo::APP_ID),
            name: SharedString::from("RF Doctor"),
            version: SharedString::from("1.0.0"),
            author: SharedString::from("Metis"),
            description: SharedString::from(
                "Noise floor, self-noise test, repeater reach and one-tap fixes (simulated radio).",
            ),
            icon: SharedString::from("⌇"),
            storage: SharedString::from("flash"),
            size_label: SharedString::from(format!("{} KB", RF_MAP.len().div_ceil(1024))),
            installed: false,
            can_move: false,
            needs: SharedString::new(),
        },
        MarketAppItem {
            id: SharedString::from("signal"),
            name: SharedString::from("Signal"),
            version: SharedString::from("1.1.0"),
            author: SharedString::from("Metis"),
            description: SharedString::from("SIGNAL.MAP probe (demo stub)."),
            icon: SharedString::from("⌁"),
            storage: SharedString::from("flash"),
            size_label: SharedString::from("56 KB"),
            installed: false,
            can_move: false,
            needs: SharedString::new(),
        },
        MarketAppItem {
            id: SharedString::from("theme-terminal"),
            name: SharedString::from("Terminal Green"),
            version: SharedString::from("1.0.0"),
            author: SharedString::from("Community"),
            description: SharedString::from("Theme pack (demo — not applied)."),
            icon: SharedString::from("🎨"),
            storage: SharedString::from("flash"),
            size_label: SharedString::from("12 KB"),
            installed: false,
            can_move: false,
            needs: SharedString::new(),
        },
        MarketAppItem {
            id: SharedString::from("lang-pt"),
            name: SharedString::from("Português"),
            version: SharedString::from("1.0.0"),
            author: SharedString::from("Community"),
            description: SharedString::from("Language pack (demo — not applied)."),
            icon: SharedString::from("Aa"),
            storage: SharedString::from("flash"),
            size_label: SharedString::from("8 KB"),
            installed: false,
            can_move: false,
            needs: SharedString::new(),
        },
    ]
}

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

fn channel_hex_for(c: &Conversation, secrets: &HashMap<u32, String>) -> String {
    if c.kind != ConversationKind::Channel {
        return String::new();
    }
    if let Some(hex) = secrets.get(&c.id) {
        return hex.clone();
    }
    metis_mesh_core::meshcore::ChannelSecret::from_hashtag(&c.title).to_hex()
}

fn apply_channel_share(ui: &MetisMeshWindow, name: &str, secret_hex: &str, is_private: bool) {
    ui.set_open_conversation_secret(SharedString::from(secret_hex));
    let uri = metis_mesh_core::meshcore::ChannelSecret::invite_uri(name, secret_hex, is_private);
    ui.set_channel_share_uri(SharedString::from(uri.as_str()));
    ui.set_channel_share_qr(metis_mesh_ui::qr_img::render_qr_image(&uri, 80));
}

fn to_conv_item(c: &Conversation, use_24h: bool, secrets: &HashMap<u32, String>) -> ConversationItem {
    let is_private = c.kind == ConversationKind::Channel && c.region_scope == "Private";
    let secret = channel_hex_for(c, secrets);
    ConversationItem {
        id: c.id as i32,
        node_id: c.node_id as i32,
        // Drop leading emoji so WASM (often without color-emoji fonts) still shows the name;
        // the glyph stays in `avatar`.
        title: SharedString::from(display_label(&c.title).as_str()),
        avatar: SharedString::from(avatar_glyph(&c.title)),
        accent: rgb_to_color(accent_rgb(c.node_id)),
        is_dm: c.kind == ConversationKind::Dm,
        is_private,
        secret: SharedString::from(secret.as_str()),
        region_scope: SharedString::from(c.region_scope.as_str()),
        preview: SharedString::from(strip_share_links(&c.last_preview).as_str()),
        time: SharedString::from(format_list_timestamp(&c.last_time, use_24h)),
        unread: c.unread as i32,
        has_mention: c.has_mention,
    }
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
    let contact_share_key = parsed.shared_contact_pubkey.unwrap_or_default();
    let contact_saved = (!contact_share.is_empty()
        && saved_contacts
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(&contact_share)))
        || (!contact_share_key.is_empty()
            && saved_contacts.iter().any(|c| {
                c.name
                    == format!(
                        "Contact {}",
                        contact_share_key.chars().take(8).collect::<String>().to_uppercase()
                    )
            }));
    let (gps_label, gps_lat, gps_lon) = match parsed.gps_coords {
        Some((lat, lon)) => (format_coords(lat, lon), lat as f32, lon as f32),
        None => (String::new(), 0.0, 0.0),
    };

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
    // Share links become Add/Join chips — drop the raw URI from the bubble text.
    let display_body = strip_share_links(&display_body);

    let split = metis_mesh_core::emoji::split_emoji_keys(&display_body);
    let mut emoji_items: Vec<slint::Image> = Vec::new();
    let mut missing_artwork = 0usize;
    for key in &split.keys {
        match emoji_icons.get(key) {
            Some(icon) => emoji_items.push(icon.clone()),
            None => missing_artwork += 1,
        }
    }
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

    MessageItem {
        id: m.id as i32,
        sender_name: SharedString::from(sender_split.text.as_str()),
        sender_raw: SharedString::from(m.sender_name.as_str()),
        avatar: SharedString::from(avatar_glyph(&m.sender_name)),
        accent: rgb_to_color(accent_rgb(m.sender_node_id)),
        body: SharedString::from(body_text.as_str()),
        emoji_images: ModelRc::new(VecModel::from(emoji_items)),
        sender_emoji_images: ModelRc::new(VecModel::from(sender_emoji_items)),
        timestamp: SharedString::from(format_bubble_timestamp(&m.timestamp, use_24h)),
        unix_secs: 0,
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
        contact_share_key: SharedString::from(contact_share_key),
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

fn to_contact_item(c: &Contact) -> ContactItem {
    let kind_index = match c.kind {
        NodeKind::Companion => 0,
        NodeKind::Repeater => 1,
        NodeKind::Room => 2,
    };
    ContactItem {
        node_id: c.node_id as i32,
        pubkey_prefix: SharedString::from(format!("{:016x}", c.node_id as u64).as_str()),
        name: SharedString::from(c.name.as_str()),
        avatar: SharedString::from(avatar_glyph(&c.name)),
        accent: rgb_to_color(accent_rgb(c.node_id)),
        kind_label: SharedString::from(c.kind.label()),
        kind_index,
        favorite: c.favorite,
        saved: c.saved,
        claimed: false,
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
            glyph: "💬".into(),
            accent: rgb_to_color(0x38BDF8),
            badge: chat_unread,
            pinned: is_pinned("chat"),
        },
        AppShortcut {
            id: "contacts".into(),
            label: "Contacts".into(),
            glyph: "◎".into(),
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

fn sync_apps(ui: &MetisMeshWindow, state: &DemoState, chat_unread: i32) {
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

fn sync_conversations(ui: &MetisMeshWindow, state: &DemoState) {
    let channels: Vec<ConversationItem> = state
        .conversations
        .iter()
        .filter(|c| {
            c.kind == ConversationKind::Channel
                && (state.public_channel_visible || !c.title.eq_ignore_ascii_case("#Public"))
        })
        .map(|c| to_conv_item(c, state.use_24h, &state.channel_secrets))
        .collect();
    let dms: Vec<ConversationItem> = state
        .conversations
        .iter()
        .filter(|c| c.kind == ConversationKind::Dm)
        .map(|c| to_conv_item(c, state.use_24h, &state.channel_secrets))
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

fn sync_open_thread(ui: &MetisMeshWindow, state: &DemoState) {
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
        let is_private = conv.kind == ConversationKind::Channel && conv.region_scope == "Private";
        let hex = channel_hex_for(conv, &state.channel_secrets);
        apply_channel_share(ui, &conv.title, &hex, is_private);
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

fn sync_contacts(ui: &MetisMeshWindow, state: &DemoState) {
    let q = state.contact_search.trim().to_ascii_lowercase();
    let mut matched: Vec<&Contact> = state
        .contacts
        .iter()
        .filter(|c| {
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
    match state.contact_sort {
        0 => matched.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase())),
        1 => matched.sort_by(|a, b| a.last_heard.cmp(&b.last_heard)),
        4 => matched.sort_by(|a, b| a.hops.cmp(&b.hops).then(b.rssi_dbm.cmp(&a.rssi_dbm))),
        _ => {}
    }
    let filtered: Vec<ContactItem> = matched.into_iter().map(to_contact_item).collect();
    ui.set_contacts(ModelRc::new(VecModel::from(filtered)));
    let gps_contacts: Vec<ContactItem> = state
        .contacts
        .iter()
        .filter(|c| c.lat.is_some() && c.lon.is_some())
        .map(to_contact_item)
        .collect();
    ui.set_map_contacts(ModelRc::new(VecModel::from(gps_contacts)));
    ui.set_total_contacts(state.contacts.len() as i32);
}

fn sync_sd_files(ui: &MetisMeshWindow, state: &DemoState) {
    let flash_used_kb: u64 = state
        .sd_nodes
        .iter()
        .filter(|n| n.volume == StorageVolume::Flash && !n.is_dir)
        .map(|n| n.size_kb)
        .sum();
    let flash_free_kb = FLASH_TOTAL_KB.saturating_sub(flash_used_kb);
    ui.set_flash_used_pct((((flash_used_kb * 100) / FLASH_TOTAL_KB).clamp(0, 100)) as i32);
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
    ui.set_sd_used_pct((((sd_used_kb * 100) / SD_TOTAL_KB).clamp(0, 100)) as i32);
    ui.set_sd_used_label(SharedString::from(format_size_kb(sd_used_kb)));
    ui.set_sd_free_label(SharedString::from(format_size_kb(sd_free_kb)));
    ui.set_sd_total_label(SharedString::from("32.0 GB microSD"));

    let volume_label = match state.sd_cur_volume {
        StorageVolume::Flash => "/flash",
        StorageVolume::Sd => "/sd",
    };
    let path = if let Some(dir_id) = state.sd_cur_dir {
        state
            .sd_nodes
            .iter()
            .find(|n| n.id == dir_id)
            .map(|n| format!("{volume_label}/{}", n.name))
            .unwrap_or_else(|| volume_label.to_string())
    } else {
        volume_label.to_string()
    };
    ui.set_sd_current_path(SharedString::from(path));

    let mut entries: Vec<SdEntry> = state
        .sd_nodes
        .iter()
        .filter(|n| n.volume == state.sd_cur_volume && n.parent_id == state.sd_cur_dir)
        .map(|n| {
            let item_count = if n.is_dir {
                state
                    .sd_nodes
                    .iter()
                    .filter(|c| c.parent_id == Some(n.id))
                    .count() as i32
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
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    ui.set_sd_entries(ModelRc::new(VecModel::from(entries)));
}

fn sync_market(ui: &MetisMeshWindow, state: &DemoState) {
    ui.set_market_online_apps(ModelRc::new(VecModel::from(state.market_online.clone())));
    ui.set_market_installed_apps(ModelRc::new(VecModel::from(state.market_installed.clone())));
    ui.set_market_sideload_apps(ModelRc::new(VecModel::from(Vec::<MarketAppItem>::new())));
    ui.set_market_categories(ModelRc::new(VecModel::from(vec![
        SharedString::from("Applications"),
        SharedString::from("Themes"),
        SharedString::from("Languages"),
    ])));
}

fn show_toast(ui: &MetisMeshWindow, kind: &str, title: &str, message: &str) {
    ui.set_toast_kind(SharedString::from(kind));
    ui.set_toast_title(SharedString::from(title));
    ui.set_toast_message(SharedString::from(message));
    ui.set_toast_visible(true);
}

/// Visible chat composer glyphs come from `composer-runs`, not the transparent TextInput.
/// Keep a text-only run list in sync (emoji pack is firmware/SD; demo shows codepoints as text).
fn sync_composer_runs(ui: &MetisMeshWindow, text: &str) {
    let mut runs: Vec<ComposerRun> = Vec::new();
    for piece in metis_mesh_core::emoji::split_emoji_runs(text) {
        let chunk = match piece {
            metis_mesh_core::emoji::EmojiRun::Text(t) => t,
            metis_mesh_core::emoji::EmojiRun::Emoji(cp) => {
                char::from_u32(cp).map(|c| c.to_string()).unwrap_or_default()
            }
        };
        if chunk.is_empty() {
            continue;
        }
        let trimmed_end = chunk.trim_end_matches(' ');
        let trailing_spaces = chunk.len() - trimmed_end.len();
        if !trimmed_end.is_empty() {
            runs.push(ComposerRun {
                is_emoji: false,
                text: SharedString::from(trimmed_end),
                icon: Image::default(),
            });
        }
        for _ in 0..trailing_spaces {
            runs.push(ComposerRun {
                is_emoji: false,
                text: SharedString::from(" "),
                icon: Image::default(),
            });
        }
    }
    ui.set_composer_runs(ModelRc::new(VecModel::from(runs)));
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    /// Last shell surface, updated from the Slint timer (safe to read from JS).
    static DEMO_UI_MODE: RefCell<&'static str> = const { RefCell::new("none") };
}

#[cfg(target_arch = "wasm32")]
fn publish_ui_mode(ui: &MetisMeshWindow) {
    let mode: &'static str = if ui.get_booting() {
        "boot"
    } else if ui.get_locked() {
        "lock"
    } else if ui.get_shade_open() {
        "shade"
    } else if ui.get_drawer_open() {
        "drawer"
    } else {
        match ui.get_active_app().as_str() {
            "home" | "" => "home",
            _ => "app",
        }
    };
    DEMO_UI_MODE.with(|slot| *slot.borrow_mut() = mode);
    // Publish on the JS global so the demo page can poll without WASM exports.
    let global = js_sys::global();
    let _ = js_sys::Reflect::set(
        &global,
        &wasm_bindgen::JsValue::from_str("__mmosUiMode"),
        &wasm_bindgen::JsValue::from_str(mode),
    );
}

/// A fully wired demo window plus the timers that drive it (dropping a timer stops it).
pub struct DemoSession {
    pub ui: MetisMeshWindow,
    _timers: Vec<Timer>,
}

/// Starts the in-browser demo UI. Called from the wasm-bindgen entry point.
pub fn run_demo() -> Result<(), slint::PlatformError> {
    build_demo()?.ui.run()
}

/// Builds the demo window with sample chats, contacts, Market and themes, without
/// entering the event loop (used by `run_demo` and the website screenshot tool).
pub fn build_demo() -> Result<DemoSession, slint::PlatformError> {
    let ui = MetisMeshWindow::new()?;
    let settings = Settings::default();
    apply_settings(&ui, &settings);

    let themes = Rc::new(RefCell::new(demo_themes::DemoThemes::new(&ui)));
    themes.borrow_mut().poll(&ui);
    let theme_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let themes = themes.clone();
        theme_timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
            if let Some(ui) = ui_weak.upgrade() {
                themes.borrow_mut().poll(&ui);
            }
        });
    }

    ui.set_region_label(SharedString::from(
        metis_mesh_core::meshcore::region_label_from_preset(settings.lora_preset.as_str()),
    ));

    let identity = metis_mesh_core::identity::NodeIdentity::from_seed([0x42; 32]);
    let pubkey_hex = identity.public_key_hex();
    ui.set_public_key(SharedString::from(identity.public_key_short_hex().as_str()));
    {
        let (img, uri) =
            metis_mesh_ui::qr_img::render_contact_qr(ui.get_node_name().as_str(), &pubkey_hex, 104);
        ui.set_contact_qr_image(img);
        ui.set_contact_share_uri(SharedString::from(uri.as_str()));
    }

    ui.set_boot_status(SharedString::from("Starting services..."));
    {
        let ui_weak = ui.as_weak();
        Timer::single_shot(Duration::from_millis(500), move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_boot_svc_mask(31);
                ui.set_boot_status(SharedString::from("Ready"));
            }
        });
    }

    let focus = metis_mesh_ui::focus::FocusController::attach(&ui);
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
                unlock.set_pin_lock(
                    &ui,
                    ui.get_pin_lock_enabled(),
                    ui.get_unlock_pin_hash().as_str(),
                    ui.get_unlock_pin_len().max(0) as usize,
                    ui.get_unlock_pin_salt().as_str(),
                    ui.get_unlock_pin_fails().max(0) as u32,
                    ui.get_unlock_pin_lockout_until().max(0) as u32,
                    0,
                );
                unlock.tick(&ui, now_ms);
                focus.tick(&ui, now_ms);
                #[cfg(target_arch = "wasm32")]
                publish_ui_mode(&ui);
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
    ui.set_spark_bars(ModelRc::from(spark_model));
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

    // Map stub — no tile network.
    ui.set_map_has_tile_image(false);
    ui.set_map_tile_status(SharedString::from("Demo map (tiles offline)"));
    ui.set_map_availability(1); // Wi-Fi off stand-in
    ui.set_map_tiles_on_sd(0);

    let state = Rc::new(RefCell::new(DemoState {
        conversations: initial_conversations(),
        messages: initial_messages(),
        contacts: initial_contacts(),
        sd_nodes: initial_sd_nodes(),
        sd_cur_volume: StorageVolume::Sd,
        sd_cur_dir: None,
        pinned_ids: vec![
            "chat".into(),
            "contacts".into(),
            "map".into(),
            "files".into(),
            "market".into(),
            "settings".into(),
        ],
        open_conv_id: -1,
        kb_mode: settings.kb_backlight,
        use_24h: settings.use_24h,
        contact_cat_filter: 0,
        contact_sort: 0,
        contact_search: String::new(),
        next_msg_id: 100,
        market_online: seed_market_catalog(),
        market_installed: Vec::new(),
        public_channel_visible: settings.public_channel_visible,
        channel_secrets: HashMap::new(),
    }));

    {
        let st = state.borrow();
        sync_conversations(&ui, &st);
        sync_contacts(&ui, &st);
        sync_sd_files(&ui, &st);
        sync_market(&ui, &st);
    }

    // In-memory settings debounce (never written to disk).
    let settings_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let pubkey_hex = pubkey_hex.clone();
        let mut last_share_name = settings.node_name.clone();
        let mut last_region_preset = settings.lora_preset.clone();
        settings_timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
            if let Some(ui) = ui_weak.upgrade() {
                let kb = state.borrow().kb_mode;
                let snapshot = read_settings(&ui, kb);
                state.borrow_mut().use_24h = snapshot.use_24h;
                if snapshot.node_name != last_share_name {
                    last_share_name = snapshot.node_name.clone();
                    let (img, uri) = metis_mesh_ui::qr_img::render_contact_qr(
                        snapshot.node_name.as_str(),
                        &pubkey_hex,
                        104,
                    );
                    ui.set_contact_qr_image(img);
                    ui.set_contact_share_uri(SharedString::from(uri.as_str()));
                }
                if snapshot.lora_preset != last_region_preset {
                    last_region_preset = snapshot.lora_preset.clone();
                    ui.set_region_label(SharedString::from(
                        metis_mesh_core::meshcore::region_label_from_preset(
                            snapshot.lora_preset.as_str(),
                        ),
                    ));
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_toggle_pin_app(move |id| {
            let id_str = id.to_string();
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

    ui.on_brightness_changed(|_step| {});
    {
        let ui_weak = ui.as_weak();
        ui.on_copy_text(move |txt| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_show_toast(
                    SharedString::from("Key on screen"),
                    txt,
                    SharedString::from("info"),
                );
            }
        });
    }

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

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_close_conversation(move || {
            state.borrow_mut().open_conv_id = -1;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_open_conversation_id(-1);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_join_channel(move |raw_name, is_private, secret_hex| {
            let trimmed = raw_name.trim();
            if trimmed.is_empty() {
                return;
            }
            let title = if !is_private && !trimmed.starts_with('#') {
                format!("#{trimmed}")
            } else {
                trimmed.to_string()
            };
            let mut st = state.borrow_mut();
            if title.eq_ignore_ascii_case("#Public") {
                st.public_channel_visible = true;
                if let Some(id) = st
                    .conversations
                    .iter()
                    .find(|c| c.title.eq_ignore_ascii_case("#Public"))
                    .map(|c| c.id as i32)
                {
                    st.open_conv_id = id;
                }
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_public_channel_visible(true);
                    sync_conversations(&ui, &st);
                    sync_open_thread(&ui, &st);
                }
                return;
            }
            let hex = if is_private && !secret_hex.trim().is_empty() {
                secret_hex.trim().to_string()
            } else {
                metis_mesh_core::meshcore::ChannelSecret::from_hashtag(&title).to_hex()
            };
            let id = if let Some(existing) = st
                .conversations
                .iter()
                .find(|c| c.kind == ConversationKind::Channel && c.title.eq_ignore_ascii_case(&title))
            {
                existing.id as i32
            } else {
                let next_id = st.conversations.iter().map(|c| c.id).max().unwrap_or(0) + 1;
                st.channel_secrets.insert(next_id, hex.clone());
                st.conversations.push(Conversation {
                    id: next_id,
                    node_id: 0,
                    kind: ConversationKind::Channel,
                    title: title.clone(),
                    region_scope: if is_private {
                        "Private".into()
                    } else {
                        "Flood".into()
                    },
                    last_preview: format!("Joined {title}"),
                    last_time: "now".into(),
                    unread: 0,
                    has_mention: false,
                });
                next_id as i32
            };
            st.channel_secrets.insert(id as u32, hex);
            st.open_conv_id = id;
            if let Some(ui) = ui_weak.upgrade() {
                sync_conversations(&ui, &st);
                sync_open_thread(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_delete_conversation(move |id| {
            let mut st = state.borrow_mut();
            if st
                .conversations
                .iter()
                .any(|c| c.id as i32 == id && c.title.eq_ignore_ascii_case("#Public"))
            {
                st.public_channel_visible = false;
            } else {
                st.conversations.retain(|c| c.id as i32 != id);
                st.messages.retain(|m| m.conversation_id as i32 != id);
                st.channel_secrets.remove(&(id as u32));
            }
            if st.open_conv_id == id {
                st.open_conv_id = -1;
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_public_channel_visible(st.public_channel_visible);
                sync_conversations(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_conv_action(move |conv_id, action| {
            let act = action.as_str();
            let mut st = state.borrow_mut();
            if let Some(scope) = act.strip_prefix("scope:") {
                if let Some(c) = st.conversations.iter_mut().find(|c| c.id as i32 == conv_id) {
                    c.region_scope = scope.to_string();
                }
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_conversations(&ui, &st);
                sync_open_thread(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        ui.on_composer_text_changed(move |text| {
            if let Some(ui) = ui_weak.upgrade() {
                sync_composer_runs(&ui, text.as_str());
            }
        });
    }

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
                sync_composer_runs(&ui, "");
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        ui.on_load_heard_log(move |_msg_id| {
            if let Some(ui) = ui_weak.upgrade() {
                let entries = vec![
                    RxHeardEntry {
                        node_name: SharedString::from("Demo Repeater N"),
                        snr: SharedString::from("+6.5 dB"),
                        positive: true,
                    },
                    RxHeardEntry {
                        node_name: SharedString::from("Demo Companion"),
                        snr: SharedString::from("-2.0 dB"),
                        positive: false,
                    },
                ];
                ui.set_rx_heard_log(ModelRc::new(VecModel::from(entries)));
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_filter_contacts(move |filt, sort, query| {
            let mut st = state.borrow_mut();
            st.contact_cat_filter = filt;
            st.contact_sort = sort;
            st.contact_search = query.to_string();
            if let Some(ui) = ui_weak.upgrade() {
                sync_contacts(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_clock_format_changed(move |use_24h| {
            state.borrow_mut().use_24h = use_24h;
            if let Some(ui) = ui_weak.upgrade() {
                let st = state.borrow();
                sync_conversations(&ui, &st);
                sync_open_thread(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_sd_open_dir(move |id| {
            let mut st = state.borrow_mut();
            if let Some(node) = st.sd_nodes.iter().find(|n| n.id == id) {
                if node.is_dir {
                    st.sd_cur_dir = Some(node.id);
                }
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
            if let Some(cur) = st.sd_cur_dir {
                st.sd_cur_dir = st
                    .sd_nodes
                    .iter()
                    .find(|n| n.id == cur)
                    .and_then(|n| n.parent_id);
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_sd_files(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_sd_open_explorer(move |path| {
            let mut st = state.borrow_mut();
            let p = path.to_ascii_lowercase();
            st.sd_cur_volume = if p.contains("flash") {
                StorageVolume::Flash
            } else {
                StorageVolume::Sd
            };
            st.sd_cur_dir = None;
            if let Some(ui) = ui_weak.upgrade() {
                sync_sd_files(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        ui.on_factory_reset_requested(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let defaults = Settings::default();
                apply_settings(&ui, &defaults);
                show_toast(
                    &ui,
                    "info",
                    "Factory Reset",
                    "Demo settings restored (in memory only).",
                );
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        ui.on_show_toast(move |title, message, kind| {
            if let Some(ui) = ui_weak.upgrade() {
                show_toast(&ui, kind.as_str(), title.as_str(), message.as_str());
            }
        });
    }

    ui.on_send_advert(|mode| {
        let _ = mode;
    });
    ui.on_download_map_tiles(|| {});
    ui.on_refresh_map_tiles(|| {});
    ui.on_pan_map(|_dx, _dy| {});
    ui.on_recenter_map(|| {});

    // --- Fake Market (no network) ---
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_market_refresh(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.set_market_syncing(true);
            ui.set_market_status_banner(SharedString::from("Syncing demo catalog…"));
            ui.set_market_status_is_error(false);
            let ui_weak = ui.as_weak();
            let state = state.clone();
            Timer::single_shot(Duration::from_millis(700), move || {
                if let Some(ui) = ui_weak.upgrade() {
                    // Re-seed any missing online rows that were not installed.
                    let installed_ids: Vec<String> = state
                        .borrow()
                        .market_installed
                        .iter()
                        .map(|a| a.id.to_string())
                        .collect();
                    {
                        let mut st = state.borrow_mut();
                        st.market_online = seed_market_catalog()
                            .into_iter()
                            .filter(|a| !installed_ids.iter().any(|id| id == a.id.as_str()))
                            .collect();
                        sync_market(&ui, &st);
                    }
                    ui.set_market_syncing(false);
                    ui.set_market_status_banner(SharedString::from("Demo catalog updated"));
                }
            });
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_market_install_online(move |id| {
            let id_str = id.to_string();
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.set_market_syncing(true);
            ui.set_market_status_banner(SharedString::from(format!("Installing {id_str}…")));
            ui.set_market_status_is_error(false);
            let ui_weak = ui.as_weak();
            let state = state.clone();
            Timer::single_shot(Duration::from_millis(900), move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let mut st = state.borrow_mut();
                    if let Some(pos) = st
                        .market_online
                        .iter()
                        .position(|a| a.id.as_str() == id_str)
                    {
                        let mut item = st.market_online.remove(pos);
                        item.installed = true;
                        let name = item.name.to_string();
                        st.market_installed.push(item);
                        sync_market(&ui, &st);
                        ui.set_market_syncing(false);
                        ui.set_market_status_banner(SharedString::from(format!(
                            "Installed {name} (demo)"
                        )));
                        show_toast(&ui, "success", "Installed", &name);
                    } else {
                        ui.set_market_syncing(false);
                        ui.set_market_status_banner(SharedString::from("Already installed"));
                    }
                }
            });
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_market_remove_app(move |id| {
            let id_str = id.to_string();
            let mut st = state.borrow_mut();
            if let Some(pos) = st
                .market_installed
                .iter()
                .position(|a| a.id.as_str() == id_str)
            {
                let mut item = st.market_installed.remove(pos);
                item.installed = false;
                let name = item.name.to_string();
                st.market_online.push(item);
                if let Some(ui) = ui_weak.upgrade() {
                    sync_market(&ui, &st);
                    show_toast(&ui, "info", "Removed", &name);
                }
            }
        });
    }

    // RF Doctor is the one Market app with a live VM in the browser.
    let rf_doctor: Rc<RefCell<Option<RfDoctorDemo>>> = Rc::new(RefCell::new(None));
    let rf_started = Instant::now();
    let rf_secs = move || rf_started.elapsed().as_secs().min(u64::from(u32::MAX)) as u32;
    let rf_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let rf_doctor = rf_doctor.clone();
        rf_timer.start(TimerMode::Repeated, Duration::from_millis(1000), move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut slot = rf_doctor.borrow_mut();
            if slot.as_mut().is_some_and(|app| app.tick(&ui, 0, rf_secs()).is_err()) {
                slot.take();
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let rf_doctor = rf_doctor.clone();
        ui.on_market_app_action(move |act| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut slot = rf_doctor.borrow_mut();
            if slot.as_mut().is_some_and(|app| app.tick(&ui, act, rf_secs()).is_err()) {
                slot.take();
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let rf_doctor = rf_doctor.clone();
        ui.on_market_launch_app(move |id| {
            let id_str = id.to_string();
            if id_str == rf_doctor_demo::APP_ID {
                let Some(ui) = ui_weak.upgrade() else { return };
                match RfDoctorDemo::new(RF_MAP) {
                    Ok(mut app) => {
                        if app.open(&ui, rf_secs()).is_ok() {
                            *rf_doctor.borrow_mut() = Some(app);
                        }
                    }
                    Err(e) => {
                        ui.set_market_status_banner(SharedString::from(e.as_str()));
                        ui.set_market_status_is_error(true);
                    }
                }
                return;
            }
            let st = state.borrow();
            let name = st
                .market_installed
                .iter()
                .chain(st.market_online.iter())
                .find(|a| a.id.as_str() == id_str)
                .map(|a| a.name.to_string())
                .unwrap_or_else(|| id_str.clone());
            let version = st
                .market_installed
                .iter()
                .find(|a| a.id.as_str() == id_str)
                .map(|a| a.version.to_string())
                .unwrap_or_else(|| "demo".into());
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_market_active_app_id(SharedString::from(id_str.as_str()));
                ui.set_market_active_app_name(SharedString::from(name.as_str()));
                ui.set_market_active_app_version(SharedString::from(version.as_str()));
                ui.set_market_active_app_storage(SharedString::from("demo"));
                ui.set_market_status_banner(SharedString::from(
                    "Demo stub — host widgets are offline in the browser.",
                ));
                ui.set_market_status_is_error(false);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let rf_doctor = rf_doctor.clone();
        ui.on_market_close_app(move || {
            rf_doctor.borrow_mut().take();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_market_host_widgets(ModelRc::new(VecModel::<metis_mesh_ui::HostWidgetItem>::default()));
                ui.set_market_host_list_rows(ModelRc::new(VecModel::<metis_mesh_ui::MarketListRow>::default()));
                ui.set_market_active_app_id(SharedString::from(""));
                ui.set_market_active_app_name(SharedString::from(""));
                ui.set_market_active_app_version(SharedString::from(""));
                ui.set_market_active_app_storage(SharedString::from(""));
            }
        });
    }

    ui.on_market_install_sideload(|_id| {});
    ui.on_market_move_app(|_id| {});
    ui.on_market_category_changed(|_cat| {});

    Ok(DemoSession {
        ui,
        _timers: vec![focus_timer, settings_timer, theme_timer, rf_timer],
    })
}

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

/// Shell surface for contextual gesture tips.
///
/// Returns one of: `boot`, `lock`, `home`, `shade`, `drawer`, `app`, or `none`.
/// Updated from the Slint frame timer; safe to call from JS at any time.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub fn demo_ui_mode() -> String {
    DEMO_UI_MODE.with(|slot| (*slot.borrow()).to_string())
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen(start))]
pub fn wasm_main() {
    #[cfg(target_arch = "wasm32")]
    console_error_panic_hook::set_once();
    if let Err(e) = run_demo() {
        // Panicking surfaces through console_error_panic_hook in the browser.
        panic!("Metis demo failed: {e:?}");
    }
}
