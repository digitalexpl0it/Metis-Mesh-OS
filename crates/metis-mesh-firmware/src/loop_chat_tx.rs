//! Outgoing channel TX helpers (carved from `async fn main`).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use embassy_time::Instant;
use esp_println::println;
use metis_mesh_core::gps::{format_time_hm, parse_tz_offset_secs};
use metis_mesh_core::meshcore::{
    ChannelSecret, DedupCache, GroupMessage, Packet, PayloadType, RouteType,
};
use metis_mesh_core::records::StoredMessage;
use metis_mesh_ui::{MessageItem, MetisMeshWindow};
use slint::SharedString;

use crate::display::EmojiRegistry;
use crate::history::SdAppendCursor;
use crate::radio::{AirtimeTracker, Sx1262Radio};
use crate::sd::SdService;
use crate::storage::{InternalFlash, MessageStore};
use crate::{
    show_toast, stored_message_to_item, sync_public_messages_to_ui, ExtraChannel,
    DEFAULT_VISIBLE_MESSAGES,
};

/// RAM window per conversation; older bubbles stay in the flash ring only.
const MAX_RAM_MESSAGES: usize = 64;
/// TX hashes remembered for repeat/echo detection on our own flood messages.
const MAX_RECENT_TX: usize = 32;

/// Outgoing channel message TX (#Public or any user-joined channel).
///
/// Deferred (not dropped) while the spectrum sweep owns the radio. The bubble is shown
/// optimistically and `render_now` flushes one frame before the blocking LoRa TX; the
/// result is then persisted to flash (and the SD archive when `save_to_sd` is on).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn pump_outgoing(
    ui: &MetisMeshWindow,
    pending_chat_tx: &RefCell<Option<String>>,
    spec_owns_radio: bool,
    render_now: &mut dyn FnMut(),
    radio: &mut Option<Sx1262Radio<'_, '_>>,
    airtime: &mut AirtimeTracker,
    dedup: &mut DedupCache<64>,
    tx_flood_total: &mut i32,
    recent_tx_hashes: &mut Vec<([u8; 8], i32, i32)>,
    msg_store: &mut MessageStore,
    kv: &mut InternalFlash,
    sd: &mut Option<SdService<'_, '_>>,
    sd_msg_archive: &mut SdAppendCursor,
    public_messages: &RefCell<Vec<MessageItem>>,
    public_visible_limit: &Cell<usize>,
    public_unread: &Cell<i32>,
    extra_channels: &RefCell<Vec<ExtraChannel>>,
    public_secret: &ChannelSecret,
    emoji_registry: &RefCell<EmojiRegistry>,
    next_msg_id: &Cell<i32>,
    wall_clock: Option<(u32, Instant, u8)>,
    refresh_public_conv: &dyn Fn(&MetisMeshWindow, &str, &str, i32),
) {
    if spec_owns_radio {
        return;
    }
    let Some(body) = pending_chat_tx.borrow_mut().take() else {
        return;
    };
    let active_conv_id = ui.get_open_conversation_id().max(0);
    let (tx_secret, tx_channel_tag) = if active_conv_id == 0 {
        (*public_secret, String::from("#Public"))
    } else {
        extra_channels
            .borrow()
            .iter()
            .find(|c| c.id == active_conv_id)
            .map(|c| (c.secret, c.name.clone()))
            .unwrap_or_else(|| (*public_secret, String::from("#Public")))
    };
    let sender = ui.get_node_name();
    let ts = match wall_clock {
        Some((base_unix, synced_at, _)) => {
            base_unix.saturating_add(synced_at.elapsed().as_secs() as u32)
        }
        None => (Instant::now().as_secs() & 0xFFFF_FFFF) as u32,
    };
    let time_label = if ts >= 1_700_000_000 {
        let tz = parse_tz_offset_secs(ui.get_timezone().as_str());
        format_time_hm(ts, tz, ui.get_use_24h())
    } else {
        String::from("now")
    };
    let grp = GroupMessage {
        timestamp: ts,
        txt_type: 0,
        sender: String::from(sender.as_str()),
        body: body.clone(),
    };
    let payload = grp.encrypt(&tx_secret);
    let pkt = Packet::new(RouteType::Flood, PayloadType::GrpTxt, payload);
    let tx_hash = pkt.dedup_hash();
    let id = next_msg_id.get();
    next_msg_id.set(id + 1);
    // Optimistic UI: show the outgoing bubble immediately before blocking on LoRa TX.
    let mut stored = StoredMessage {
        id: id as u32,
        conversation_id: active_conv_id as u32,
        timestamp_s: ts,
        outgoing: true,
        tx_ok: true,
        has_self_mention: false,
        hops: 0,
        byte_len: body.len().min(u16::MAX as usize) as u16,
        rssi_dbm: 0,
        snr_x10: 0,
        sender_name: String::from(sender.as_str()),
        body: body.clone(),
        channel_tag: tx_channel_tag,
        time_label: time_label.clone(),
    };
    let mut item =
        stored_message_to_item(&stored, &emoji_registry.borrow(), ui.get_node_name().as_str());
    item.status = SharedString::from("sending");
    if active_conv_id == 0 {
        let mut msgs = public_messages.borrow_mut();
        if msgs.len() >= MAX_RAM_MESSAGES {
            msgs.remove(0);
        }
        msgs.push(item);
        if ui.get_open_conversation_id() == 0 {
            sync_public_messages_to_ui(ui, &msgs, public_visible_limit.get());
        }
    } else {
        let mut chs = extra_channels.borrow_mut();
        if let Some(ch) = chs.iter_mut().find(|c| c.id == active_conv_id) {
            if ch.messages.len() >= MAX_RAM_MESSAGES {
                ch.messages.remove(0);
            }
            ch.messages.push(item);
            if ui.get_open_conversation_id() == active_conv_id {
                sync_public_messages_to_ui(ui, &ch.messages, DEFAULT_VISIBLE_MESSAGES);
            }
        }
    }
    // Render one frame right away so the user sees their bubble with zero TX wait.
    render_now();

    let mut tx_ok = false;
    match (radio.as_mut(), pkt.encode()) {
        (Some(r), Ok(wire)) => match r.transmit(&wire) {
            Ok(()) => {
                tx_ok = true;
                airtime.note_tx(r.config().estimate_airtime_ms(wire.len()));
                dedup.check_and_insert(tx_hash);
                *tx_flood_total += 1;
                println!(
                    "Metis Mesh OS: LoRa TX #Public ({} B, ~{} ms): {}",
                    wire.len(),
                    r.config().estimate_airtime_ms(wire.len()),
                    body
                );
            }
            Err(e) => {
                airtime.note_err();
                println!("Metis Mesh OS: LoRa TX #Public failed ({e:?})");
                show_toast(ui, "error", "Message TX Failed", &format!("{e:?}"));
            }
        },
        (None, _) => {
            show_toast(ui, "warn", "Radio Offline", "SX1262 did not initialize at boot.");
        }
        (_, Err(e)) => {
            println!("Metis Mesh OS: #Public encode failed ({e:?})");
        }
    }
    if tx_ok {
        if recent_tx_hashes.len() >= MAX_RECENT_TX {
            recent_tx_hashes.remove(0);
        }
        recent_tx_hashes.push((tx_hash, id, active_conv_id));
    }
    stored.tx_ok = tx_ok;
    // Keep byte_len as plaintext body size (not full on-air wire length).
    let _ = msg_store.append(kv, &stored);
    if ui.get_save_to_sd() {
        if let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) {
            if let Err(e) = sd_msg_archive.append_message(service, &stored) {
                println!("Metis Mesh OS: SD message archive append failed ({e:?})");
            }
        }
    }
    {
        let mut msgs = public_messages.borrow_mut();
        if let Some(last) = msgs.iter_mut().rev().find(|m| m.id == id) {
            last.status = SharedString::from(if tx_ok { "sent" } else { "failed" });
        }
        if ui.get_open_conversation_id() == 0 {
            sync_public_messages_to_ui(ui, &msgs, public_visible_limit.get());
        }
    }
    refresh_public_conv(
        ui,
        &format!("{}: {}", sender, body),
        time_label.as_str(),
        public_unread.get(),
    );
}
