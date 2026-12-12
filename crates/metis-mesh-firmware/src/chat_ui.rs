//! Public chat message ↔ Slint bridging, mention checks, and SNR/role/color helpers.

use alloc::format;

use metis_mesh_core::avatar::{accent_rgb_for_name, avatar_glyph};
use metis_mesh_core::meshcore::NodeRole;
use metis_mesh_core::records::StoredMessage;
use metis_mesh_ui::MessageItem;
use slint::{Color, ModelRc, SharedString, VecModel};

use crate::contacts::parse_or_derive_pubkey;
use crate::display::EmojiRegistry;
use metis_mesh_ui::MetisMeshWindow;

pub(crate) fn contains_mention_ci(body: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let body_low = body.to_ascii_lowercase();
    let name_low = name.to_ascii_lowercase();
    let plain = format!("@{name_low}");
    let bracketed = format!("@[{name_low}]");
    body_low.contains(&plain) || body_low.contains(&bracketed)
}

pub(crate) fn rgb_color_u32(rgb: u32) -> Color {
    Color::from_rgb_u8(
        ((rgb >> 16) & 0xFF) as u8,
        ((rgb >> 8) & 0xFF) as u8,
        (rgb & 0xFF) as u8,
    )
}

pub(crate) fn format_snr_x10(snr_x10: i16) -> SharedString {
    let whole = snr_x10 / 10;
    let frac = (snr_x10 % 10).abs();
    let sign = if snr_x10 >= 0 { "+" } else { "" };
    SharedString::from(format!("{sign}{whole}.{frac} dB").as_str())
}

pub(crate) fn node_role_to_u8(role: NodeRole) -> u8 {
    match role {
        NodeRole::Repeater => 1,
        NodeRole::RoomServer => 2,
        _ => 0,
    }
}

pub(crate) fn contact_role_to_node_role(role: u8) -> NodeRole {
    match role {
        1 => NodeRole::Repeater,
        2 => NodeRole::RoomServer,
        _ => NodeRole::Chat,
    }
}

/// FNV-1a key for channel-name membership checks: case-insensitive and indifferent
/// to a leading '#', so `socal`, `#socal`, and `#SoCal` all key the same.
pub(crate) fn channel_name_key(name: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.trim_start_matches('#').bytes() {
        hash ^= u64::from(b.to_ascii_lowercase());
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub(crate) fn stored_message_to_item(
    m: &StoredMessage,
    emojis: &EmojiRegistry,
    local_node_name: &str,
) -> MessageItem {
    let parsed = metis_mesh_core::parser::parse_message(&m.body, local_node_name);
    let (body_without_mention, mention_before_body) = if let Some(ref pill) = parsed.mention_pill {
        let trimmed = m.body.trim_start();
        let name = pill.trim_start_matches('@');
        let bracketed = format!("@[{name}]");
        let before = trimmed.starts_with(&bracketed) || trimmed.starts_with(pill.as_str());
        let stripped = if m.body.contains(&bracketed) {
            m.body.replacen(&bracketed, "", 1)
        } else if m.body.contains(pill.as_str()) {
            m.body.replacen(pill.as_str(), "", 1)
        } else {
            m.body.clone()
        };
        (alloc::string::String::from(stripped.trim()), before)
    } else {
        (m.body.clone(), false)
    };
    let (display_text, emoji_images) = emojis.resolve_text(&body_without_mention, true);
    let (sender_display, sender_emoji_images) = emojis.resolve_text(&m.sender_name, false);
    let sender_name_ui = {
        use slint::Model;
        if !sender_display.is_empty() {
            SharedString::from(sender_display.as_str())
        } else if sender_emoji_images.row_count() == 0 {
            SharedString::from(m.sender_name.as_str())
        } else {
            SharedString::new()
        }
    };
    let contact_share = parsed.shared_contact_name.unwrap_or_default();
    let contact_share_key = parsed.shared_contact_pubkey.unwrap_or_default();
    let channel_share = parsed.shared_channel_name.unwrap_or_default();
    let channel_share_secret = parsed.shared_channel_secret.unwrap_or_default();
    let (gps_label, gps_lat, gps_lon) = match parsed.gps_coords {
        Some((lat, lon)) => (
            format!("{:.4}, {:.4}", lat, lon),
            lat as f32,
            lon as f32,
        ),
        None => (alloc::string::String::new(), 0.0, 0.0),
    };
    let status = if m.outgoing {
        if m.tx_ok {
            "sent"
        } else {
            "failed"
        }
    } else {
        "rx"
    };
    let snr = if m.outgoing {
        SharedString::new()
    } else {
        format_snr_x10(m.snr_x10)
    };
    let ts_label = if m.time_label.is_empty() {
        "saved"
    } else {
        m.time_label.as_str()
    };
    MessageItem {
        id: m.id as i32,
        sender_name: sender_name_ui,
        sender_raw: SharedString::from(m.sender_name.as_str()),
        avatar: SharedString::from(avatar_glyph(&m.sender_name).as_str()),
        accent: rgb_color_u32(accent_rgb_for_name(&m.sender_name)),
        body: SharedString::from(display_text.as_str()),
        emoji_images,
        sender_emoji_images,
        timestamp: SharedString::from(ts_label),
        unix_secs: m.timestamp_s as i32,
        status: SharedString::from(status),
        hops: i32::from(m.hops),
        heard_count: if m.outgoing { 0 } else { 1 },
        byte_len: i32::from(m.byte_len),
        rssi: i32::from(m.rssi_dbm),
        snr,
        outgoing: m.outgoing,
        has_self_mention: m.has_self_mention || parsed.has_self_mention,
        mention_pill: SharedString::from(parsed.mention_pill.as_deref().unwrap_or("")),
        mention_before_body,
        channel_tag: SharedString::from(m.channel_tag.as_str()),
        contact_share: SharedString::from(contact_share.as_str()),
        contact_share_key: SharedString::from(contact_share_key.as_str()),
        contact_saved: false,
        channel_share: SharedString::from(channel_share.as_str()),
        channel_share_secret: SharedString::from(channel_share_secret.as_str()),
        channel_joined: false,
        gps_label: SharedString::from(gps_label.as_str()),
        gps_lat,
        gps_lon,
        reaction: SharedString::new(),
    }
}

pub(crate) fn sync_public_messages_to_ui(
    ui: &MetisMeshWindow,
    msgs: &[MessageItem],
    visible_limit: usize,
) {
    let total = msgs.len();
    let start = total.saturating_sub(visible_limit);
    ui.set_has_older_messages(start > 0);
    let mut window = msgs[start..].to_vec();
    if window.iter().any(|m| !m.channel_share.is_empty()) {
        use slint::Model;
        let model = ui.get_channels();
        let mut keys = alloc::vec::Vec::with_capacity(model.row_count());
        for i in 0..model.row_count() {
            if let Some(item) = model.row_data(i) {
                keys.push(channel_name_key(item.title.as_str()));
            }
        }
        for item in window.iter_mut() {
            if !item.channel_share.is_empty() {
                item.channel_joined =
                    keys.contains(&channel_name_key(item.channel_share.as_str()));
            }
        }
    }
    if window
        .iter()
        .any(|m| !m.contact_share.is_empty() || !m.contact_share_key.is_empty())
    {
        use slint::Model;
        let model = ui.get_contacts();
        let mut node_ids = alloc::vec::Vec::with_capacity(model.row_count());
        let mut names = alloc::vec::Vec::with_capacity(model.row_count());
        for i in 0..model.row_count() {
            if let Some(c) = model.row_data(i) {
                node_ids.push(c.node_id);
                names.push(alloc::string::String::from(c.name.as_str()));
            }
        }
        for item in window.iter_mut() {
            if item.contact_saved {
                continue;
            }
            if !item.contact_share_key.is_empty() {
                let pk = parse_or_derive_pubkey(item.contact_share_key.as_str(), "");
                item.contact_saved =
                    node_ids.contains(&i32::from_le_bytes([pk[0], pk[1], pk[2], pk[3]]));
            } else if !item.contact_share.is_empty() {
                item.contact_saved = names
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(item.contact_share.as_str()));
            }
        }
    }
    ui.set_messages(ModelRc::new(VecModel::from(window)));
}