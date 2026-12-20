//! Slint callback registration helpers (keeps `async fn main` out of the L32R hot zone).

use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use metis_mesh_core::avatar::{accent_rgb_for_name, avatar_glyph};
use metis_mesh_core::meshcore::ChannelSecret;
use metis_mesh_core::settings::{
    blocked_senders_to_csv, csv_contains_id, csv_set_id, is_blocked_sender, MAX_BLOCKED_SENDERS,
};
use metis_mesh_ui::passphrase::{self as passphrase_ui, EntrySlot, Purpose, QueueSlot};
use metis_mesh_ui::{ConversationItem, MessageItem, MetisMeshWindow, RxHeardEntry};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::apps::MarketAction;
use crate::display::EmojiRegistry;
use crate::pending::{FileAction, Pending};

/// Registers a Slint callback that clones an `Rc` pending cell per closure.
macro_rules! wire {
    ($ui:expr, $hook:ident, $rc:expr, move || $body:expr) => {
        $ui.$hook($crate::intent!($rc, $body))
    };
    ($ui:expr, $hook:ident, $rc:expr, move |$arg:ident| $body:expr) => {{
        let pending = $rc.clone();
        $ui.$hook(move |$arg| $body);
    }};
}
use crate::chat_ui::{rgb_color_u32, sync_public_messages_to_ui};
use crate::{show_toast, wireless, ExtraChannel, DEFAULT_VISIBLE_MESSAGES};

#[inline(never)]
pub fn wire_files(
    ui: &MetisMeshWindow,
    pending: &Rc<RefCell<Option<FileAction>>>,
) {
    {
        let pending = pending.clone();
        ui.on_sd_open_explorer(move |path| {
            *pending.borrow_mut() = Some(FileAction::OpenPath(String::from(path.as_str())));
        });
    }
    {
        let pending = pending.clone();
        ui.on_sd_navigate_up(move || {
            *pending.borrow_mut() = Some(FileAction::NavigateUp);
        });
    }
    {
        let pending = pending.clone();
        ui.on_sd_open_dir(move |id| {
            *pending.borrow_mut() = Some(FileAction::OpenDir(id));
        });
    }
    {
        let pending = pending.clone();
        ui.on_sd_delete_entry(move |id| {
            *pending.borrow_mut() = Some(FileAction::DeleteEntry(id));
        });
    }
    {
        let pending = pending.clone();
        ui.on_sd_rename_entry(move |id, name| {
            *pending.borrow_mut() =
                Some(FileAction::RenameEntry(id, String::from(name.as_str())));
        });
    }
    {
        let pending = pending.clone();
        ui.on_sd_format_card(move || {
            *pending.borrow_mut() = Some(FileAction::FormatCard);
        });
    }
    {
        let pending = pending.clone();
        ui.on_format_flash_storage(move || {
            *pending.borrow_mut() = Some(FileAction::FormatFlash);
        });
    }
}

#[inline(never)]
pub fn wire_market(
    ui: &MetisMeshWindow,
    pending: &Rc<RefCell<Option<MarketAction>>>,
) {
    {
        let p = pending.clone();
        ui.on_market_refresh(move || {
            *p.borrow_mut() = Some(MarketAction::Refresh);
        });
    }
    {
        let p = pending.clone();
        ui.on_market_start_updates(move || {
            *p.borrow_mut() = Some(MarketAction::StartUpdates);
        });
    }
    {
        let p = pending.clone();
        ui.on_market_cancel_updates(move || {
            *p.borrow_mut() = Some(MarketAction::CancelUpdates);
        });
    }
    {
        let p = pending.clone();
        ui.on_market_category_changed(move |cat| {
            *p.borrow_mut() = Some(MarketAction::SetCategory(String::from(cat.as_str())));
        });
    }
    {
        let p = pending.clone();
        ui.on_market_launch_app(move |id| {
            *p.borrow_mut() = Some(MarketAction::Launch(String::from(id.as_str())));
        });
    }
    {
        let p = pending.clone();
        ui.on_market_close_app(move || {
            *p.borrow_mut() = Some(MarketAction::Close);
        });
    }
    {
        let p = pending.clone();
        ui.on_market_app_action(move |act| {
            *p.borrow_mut() = Some(MarketAction::AppEvent(act));
        });
    }
    {
        let p = pending.clone();
        ui.on_market_app_textfield(move |act, text| {
            *p.borrow_mut() = Some(MarketAction::TextFieldSubmit {
                action_id: act,
                text: String::from(text.as_str()),
            });
        });
    }
    {
        let p = pending.clone();
        ui.on_market_install_sideload(move |file| {
            *p.borrow_mut() = Some(MarketAction::InstallSideload(String::from(file.as_str())));
        });
    }
    {
        let p = pending.clone();
        ui.on_market_install_online(move |id| {
            *p.borrow_mut() = Some(MarketAction::InstallOnline(String::from(id.as_str())));
        });
    }
    {
        let p = pending.clone();
        ui.on_market_remove_app(move |id| {
            *p.borrow_mut() = Some(MarketAction::Remove(String::from(id.as_str())));
        });
    }
    {
        let p = pending.clone();
        ui.on_market_move_app(move |id| {
            *p.borrow_mut() = Some(MarketAction::Move(String::from(id.as_str())));
        });
    }
}

#[inline(never)]
pub fn wire_discover(
    ui: &MetisMeshWindow,
    scan: &Rc<Cell<bool>>,
    add: &Rc<RefCell<Option<String>>>,
    fav: &Rc<RefCell<Option<String>>>,
    filter: &Rc<Cell<Option<bool>>>,
) {
    wire!(ui, on_discover_scan_now, scan, move || true);
    {
        let pending = add.clone();
        ui.on_discover_add_contact(move |prefix| {
            *pending.borrow_mut() = Some(String::from(prefix.as_str()));
        });
    }
    {
        let pending = fav.clone();
        ui.on_discover_toggle_favorite(move |prefix| {
            *pending.borrow_mut() = Some(String::from(prefix.as_str()));
        });
    }
    {
        let pending = filter.clone();
        ui.on_discover_filter_changed(move |ro| pending.set(Some(ro)));
    }
}

#[inline(never)]
pub fn wire_contacts_crud(
    ui: &MetisMeshWindow,
    delete: &Rc<RefCell<Option<String>>>,
    add: &Rc<RefCell<Option<(String, String)>>>,
    block: &Rc<RefCell<Option<String>>>,
) {
    {
        let pending = delete.clone();
        ui.on_delete_contact(move |prefix| {
            *pending.borrow_mut() = Some(String::from(prefix.as_str()));
        });
    }
    {
        let pending = add.clone();
        ui.on_add_contact(move |name, key| {
            *pending.borrow_mut() = Some((
                String::from(name.as_str()),
                String::from(key.as_str()),
            ));
        });
    }
    {
        let pending = block.clone();
        ui.on_block_contact(move |prefix| {
            *pending.borrow_mut() = Some(String::from(prefix.as_str()));
        });
    }
}

/// Wire Market + Files + Discover + contact CRUD from a shared [`Pending`] bundle.
#[inline(never)]
pub fn wire_common(ui: &MetisMeshWindow, pending: &Pending) {
    wire_files(ui, &pending.files);
    wire_market(ui, &pending.market);
    wire_discover(
        ui,
        &pending.discover_scan,
        &pending.discover_add,
        &pending.discover_fav,
        &pending.discover_filter,
    );
    wire_contacts_crud(
        ui,
        &pending.delete_contact,
        &pending.add_contact,
        &pending.block_contact,
    );
}

/// Publishes the in-RAM blocklist to Settings UI + the CSV property the settings debouncer saves.
#[inline(never)]
pub fn sync_blocked_users_ui(ui: &MetisMeshWindow, blocked: &[String]) {
    let items: Vec<SharedString> = blocked
        .iter()
        .map(|s| SharedString::from(s.as_str()))
        .collect();
    ui.set_blocked_users(ModelRc::new(VecModel::from(items)));
    ui.set_blocked_senders_csv(SharedString::from(
        blocked_senders_to_csv(blocked).as_str(),
    ));
}

/// Adds `name` to the blocklist (capped), syncs UI/CSV, returns `true` if newly added.
///
/// Stores a canonical [`metis_mesh_core::settings::sender_block_key`] so chat display
/// names (emoji stripped) still match MeshCore wire names on RX.
#[inline(never)]
pub fn block_sender_name(
    ui: &MetisMeshWindow,
    blocked_senders: &RefCell<Vec<String>>,
    name: &str,
) -> bool {
    let key = metis_mesh_core::settings::sender_block_key(name);
    if key.is_empty() {
        return false;
    }
    let mut blocked = blocked_senders.borrow_mut();
    if is_blocked_sender(&blocked, &key) {
        sync_blocked_users_ui(ui, &blocked);
        return false;
    }
    if blocked.len() >= MAX_BLOCKED_SENDERS {
        show_toast(ui, "warn", "Block List Full", "Unblock someone first");
        return false;
    }
    blocked.push(key);
    sync_blocked_users_ui(ui, &blocked);
    true
}

/// Drops in-RAM messages whose sender matches the blocklist (public + joined channels).
#[inline(never)]
pub fn purge_blocked_messages(
    public_messages: &RefCell<Vec<MessageItem>>,
    extra_channels: &RefCell<Vec<ExtraChannel>>,
    blocked: &[String],
) {
    public_messages.borrow_mut().retain(|m| {
        let raw = m.sender_raw.as_str();
        let name = if raw.is_empty() {
            m.sender_name.as_str()
        } else {
            raw
        };
        !is_blocked_sender(blocked, name)
    });
    for ch in extra_channels.borrow_mut().iter_mut() {
        ch.messages.retain(|m| {
            let raw = m.sender_raw.as_str();
            let name = if raw.is_empty() {
                m.sender_name.as_str()
            } else {
                raw
            };
            !is_blocked_sender(blocked, name)
        });
    }
}

/// Settings > Connections: Wi-Fi / BLE commands go straight to the non-blocking wireless
/// queue. Manually entered Wi-Fi passwords are staged in `wifi_pass` until the radio confirms
/// a connection, so a typo never poisons the saved Quick Settings auto-connect credentials.
#[inline(never)]
pub fn wire_wireless(ui: &MetisMeshWindow, wifi_pass: &Rc<RefCell<Option<String>>>) {
    {
        let ui_weak = ui.as_weak();
        ui.on_wifi_scan(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_wifi_scanning(true);
            }
            wireless::send_cmd(wireless::WirelessCmd::WifiScan);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let pending_pass = wifi_pass.clone();
        ui.on_wifi_connect(move |ssid, pass| {
            *pending_pass.borrow_mut() = Some(String::from(pass.as_str()));
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_wifi_status(SharedString::from(format!("Connecting to {ssid}…").as_str()));
            }
            wireless::send_cmd(wireless::WirelessCmd::WifiConnect {
                ssid: String::from(ssid.as_str()),
                passphrase: String::from(pass.as_str()),
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let pending_pass = wifi_pass.clone();
        ui.on_wifi_disconnect(move || {
            *pending_pass.borrow_mut() = None;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_wifi_ssid(SharedString::from(""));
                ui.set_wifi_saved_passphrase(SharedString::from(""));
                ui.set_wifi_status(SharedString::from("Disconnected"));
            }
            wireless::send_cmd(wireless::WirelessCmd::WifiDisconnect);
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_bt_scan(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_bt_scanning(true);
            }
            wireless::send_cmd(wireless::WirelessCmd::BtScan);
        });
    }
    // Drops every stored BLE bond; the wireless task persists the empty table through
    // `BtBondsChanged`, which refreshes the bond count in the UI.
    ui.on_bt_forget(move || {
        wireless::send_cmd(wireless::WirelessCmd::ForgetBonds);
    });
    {
        let ui_weak = ui.as_weak();
        ui.on_bt_pair(move |name, _pin| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_bt_status(SharedString::from(format!("Selected: {name}").as_str()));
                show_toast(&ui, "info", "Bluetooth LE", &format!("Advertising for {name}"));
            }
        });
    }
}

/// Encrypted backups + Claim password overlay. The callbacks only open the overlay and
/// collect keys; the PBKDF2 work runs later in the render loop (`pending_backup`), so a
/// slow derivation never happens inside a Slint callback.
#[inline(never)]
pub fn wire_passphrase(
    ui: &MetisMeshWindow,
    passphrase: &Rc<EntrySlot>,
    pending_backup: &Rc<QueueSlot>,
    claim_target: &Rc<Cell<Option<[u8; 32]>>>,
) {
    {
        let ui_weak = ui.as_weak();
        let slot = passphrase.clone();
        ui.on_export_backup_sd(move || {
            if let Some(ui) = ui_weak.upgrade() {
                passphrase_ui::open(&ui, &slot, Purpose::Export);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let slot = passphrase.clone();
        ui.on_import_backup_sd(move || {
            if let Some(ui) = ui_weak.upgrade() {
                passphrase_ui::open(&ui, &slot, Purpose::Import);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let slot = passphrase.clone();
        ui.on_passphrase_char(move |text| {
            if let Some(ui) = ui_weak.upgrade() {
                passphrase_ui::type_text(&ui, &slot, text.as_str());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let slot = passphrase.clone();
        ui.on_passphrase_backspace(move || {
            if let Some(ui) = ui_weak.upgrade() {
                passphrase_ui::backspace(&ui, &slot);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let slot = passphrase.clone();
        let claim_target = claim_target.clone();
        ui.on_passphrase_cancel(move || {
            if let Some(ui) = ui_weak.upgrade() {
                passphrase_ui::close(&ui, &slot);
                if claim_target.take().is_none() {
                    ui.set_backup_status(SharedString::from("Backup cancelled."));
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let slot = passphrase.clone();
        let queue = pending_backup.clone();
        ui.on_passphrase_submit(move || {
            if let Some(ui) = ui_weak.upgrade() {
                passphrase_ui::submit(&ui, &slot, &queue);
            }
        });
    }
}

/// Unlock PIN setup/clear from Settings: the plaintext arrives once, is hashed immediately,
/// and only the hash is kept (bridged prop -> persisted Settings).
#[inline(never)]
pub fn wire_unlock_pin(ui: &MetisMeshWindow) {
    let ui_weak = ui.as_weak();
    ui.on_set_unlock_pin(move |pin| {
        let Some(ui) = ui_weak.upgrade() else { return };
        let pin = pin.trim();
        if pin.is_empty() {
            ui.set_unlock_pin_hash(SharedString::new());
            ui.set_unlock_pin_len(0);
            ui.set_unlock_pin_salt(SharedString::new());
            ui.set_unlock_pin_fails(0);
            ui.set_unlock_pin_lockout_until(0);
            show_toast(&ui, "info", "Unlock PIN", "PIN cleared.");
            return;
        }
        if !metis_mesh_core::settings::is_valid_unlock_pin(pin) {
            show_toast(
                &ui,
                "error",
                "Invalid PIN",
                "PIN must be 4–8 characters (letters, numbers or symbols).",
            );
            ui.set_pin_lock_enabled(false);
            return;
        }
        let mut salt = [0u8; 16];
        crate::hw_rng::fill_bytes(&mut salt);
        let salt_hex = {
            const DIGITS: &[u8; 16] = b"0123456789abcdef";
            let mut s = alloc::string::String::with_capacity(32);
            for &b in &salt {
                s.push(DIGITS[(b >> 4) as usize] as char);
                s.push(DIGITS[(b & 0x0f) as usize] as char);
            }
            s
        };
        ui.set_unlock_pin_salt(SharedString::from(salt_hex.as_str()));
        ui.set_unlock_pin_hash(SharedString::from(
            metis_mesh_core::settings::unlock_pin_hash_v2(&salt_hex, pin).as_str(),
        ));
        ui.set_unlock_pin_len(pin.chars().count() as i32);
        ui.set_unlock_pin_fails(0);
        ui.set_unlock_pin_lockout_until(0);
        show_toast(&ui, "success", "Unlock PIN", "PIN saved — required to unlock.");
    });
}

/// Inline GPS coordinate chip (`[ 📍 lat, lon ]`) -> jump to the Map view.
#[inline(never)]
pub fn wire_gps_pin(ui: &MetisMeshWindow, pending_map_focus: &Rc<RefCell<Option<(f64, f64)>>>) {
    let ui_weak = ui.as_weak();
    let pending_map_focus = pending_map_focus.clone();
    ui.on_open_gps_pin(move |lat, lon, label| {
        *pending_map_focus.borrow_mut() = Some((f64::from(lat), f64::from(lon)));
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_map_auto_follow(false);
            ui.set_active_app(SharedString::from("map"));
            let lat_e3 = (lat * 1000.0) as i32;
            let lon_e3 = (lon * 1000.0) as i32;
            show_toast(
                &ui,
                "info",
                if label.is_empty() { "Map Pin" } else { label.as_str() },
                &format!(
                    "{}.{:03}, {}.{:03}",
                    lat_e3 / 1000,
                    (lat_e3 % 1000).abs(),
                    lon_e3 / 1000,
                    (lon_e3 % 1000).abs()
                ),
            );
        }
    });
}

/// Shared #Public + user-joined channel state, owned jointly by chat callbacks and the
/// render loop.
pub struct ChatCells {
    pub public_messages: Rc<RefCell<Vec<MessageItem>>>,
    pub extra_channels: Rc<RefCell<Vec<ExtraChannel>>>,
    pub next_channel_id: Rc<Cell<i32>>,
    pub channels_dirty: Rc<Cell<bool>>,
    pub public_visible_limit: Rc<Cell<usize>>,
    pub public_unread: Rc<Cell<i32>>,
    pub mention_unread: Rc<Cell<i32>>,
    pub next_msg_id: Rc<Cell<i32>>,
    pub pending_chat_tx: Rc<RefCell<Option<String>>>,
    /// Per-outgoing-message RX repeater echo log (shown when long-pressing a sent bubble).
    pub heard_logs: Rc<RefCell<Vec<(i32, Vec<RxHeardEntry>)>>>,
    pub open_heard_msg_id: Rc<Cell<i32>>,
    pub blocked_senders: Rc<RefCell<Vec<String>>>,
    pub pending_clear_history: Rc<Cell<bool>>,
    pub pending_save_shared: Rc<RefCell<Option<(i32, String, String)>>>,
}

impl ChatCells {
    pub fn new() -> Self {
        Self {
            public_messages: Rc::new(RefCell::new(Vec::new())),
            extra_channels: Rc::new(RefCell::new(Vec::new())),
            next_channel_id: Rc::new(Cell::new(1)),
            channels_dirty: Rc::new(Cell::new(false)),
            public_visible_limit: Rc::new(Cell::new(DEFAULT_VISIBLE_MESSAGES)),
            public_unread: Rc::new(Cell::new(0)),
            mention_unread: Rc::new(Cell::new(0)),
            next_msg_id: Rc::new(Cell::new(1)),
            pending_chat_tx: Rc::new(RefCell::new(None)),
            heard_logs: Rc::new(RefCell::new(Vec::new())),
            open_heard_msg_id: Rc::new(Cell::new(-1)),
            blocked_senders: Rc::new(RefCell::new(Vec::new())),
            pending_clear_history: Rc::new(Cell::new(false)),
            pending_save_shared: Rc::new(RefCell::new(None)),
        }
    }
}

#[inline(never)]
fn channel_scope_label(is_private: bool, region: &str) -> SharedString {
    if !region.is_empty() && region != "Default" {
        SharedString::from(region)
    } else if is_private {
        SharedString::from("Private")
    } else {
        SharedString::from("Flood")
    }
}

#[inline(never)]
fn apply_channel_share(ui: &MetisMeshWindow, name: &str, secret_hex: &str, is_private: bool) {
    ui.set_open_conversation_secret(SharedString::from(secret_hex));
    let uri = ChannelSecret::invite_uri(name, secret_hex, is_private);
    ui.set_channel_share_uri(SharedString::from(uri.as_str()));
    ui.set_channel_share_qr(metis_mesh_ui::qr_img::render_qr_image(&uri, 80));
}

/// Rebuilds the Channels inbox model: #Public (when visible) followed
/// by every user-joined channel, and publishes the total unread badge.
#[inline(never)]
pub fn refresh_conversations(
    ui: &MetisMeshWindow,
    extra_channels: &RefCell<Vec<ExtraChannel>>,
    preview: &str,
    time: &str,
    unread: i32,
) {
    let mut items = Vec::new();
    let public_visible = ui.get_public_channel_visible();
    if public_visible {
        let public_hex = ChannelSecret::public().to_hex();
        items.push(ConversationItem {
            id: 0,
            node_id: 0,
            title: SharedString::from("#Public"),
            avatar: SharedString::from(avatar_glyph("#Public").as_str()),
            accent: rgb_color_u32(accent_rgb_for_name("#Public")),
            is_dm: false,
            is_private: false,
            secret: SharedString::from(public_hex.as_str()),
            region_scope: SharedString::from("Flood"),
            preview: SharedString::from(preview),
            time: SharedString::from(time),
            unread,
            has_mention: false,
        });
    }
    let mut total_unread = if public_visible { unread } else { 0 };
    for ch in extra_channels.borrow().iter() {
        total_unread += ch.unread;
        let ch_preview = ch
            .messages
            .last()
            .map(|m| format!("{}: {}", m.sender_name, m.body))
            .unwrap_or_else(|| {
                if ch.is_private {
                    String::from("Private AES-128 channel")
                } else {
                    format!("MeshCore {} channel", ch.name)
                }
            });
        let ch_time = ch
            .messages
            .last()
            .map(|m| m.timestamp.clone())
            .unwrap_or_else(|| SharedString::from("now"));
        let hex = ch.secret.to_hex();
        items.push(ConversationItem {
            id: ch.id,
            node_id: 0,
            title: SharedString::from(ch.name.as_str()),
            avatar: SharedString::from(avatar_glyph(&ch.name).as_str()),
            accent: rgb_color_u32(accent_rgb_for_name(&ch.name)),
            is_dm: false,
            is_private: ch.is_private,
            secret: SharedString::from(hex.as_str()),
            region_scope: channel_scope_label(ch.is_private, &ch.region),
            preview: SharedString::from(ch_preview.as_str()),
            time: ch_time,
            unread: ch.unread,
            has_mention: false,
        });
    }
    ui.set_channels(ModelRc::new(VecModel::from(items)));
    ui.set_unread_channels(total_unread);
}

/// Refreshes the inbox using the latest #Public message as the #Public preview.
#[inline(never)]
pub fn refresh_conversations_from_public(
    ui: &MetisMeshWindow,
    public_messages: &RefCell<Vec<MessageItem>>,
    extra_channels: &RefCell<Vec<ExtraChannel>>,
    unread: i32,
) {
    let msgs = public_messages.borrow();
    let preview = msgs
        .last()
        .map(|m| format!("{}: {}", m.sender_name, m.body))
        .unwrap_or_else(|| String::from("MeshCore #Public channel"));
    let last_time = msgs
        .last()
        .map(|m| m.timestamp.clone())
        .unwrap_or_else(|| SharedString::from(""));
    refresh_conversations(ui, extra_channels, &preview, last_time.as_str(), unread);
}

/// Chat app callbacks: conversations, channel join/remove, composer + emoji picker, send,
/// RX Heard Log, message / conversation actions and shared-contact chips. Heavy work
/// (TX, flash writes) is queued into [`ChatCells`] and drained by the render loop.
#[inline(never)]
pub fn wire_chat(
    ui: &MetisMeshWindow,
    chat: &ChatCells,
    public_secret: ChannelSecret,
    emoji_registry: &Rc<RefCell<EmojiRegistry>>,
) {
    let _public_secret = public_secret; // mesh RX decrypt uses the host-held copy
    wire_conversations(ui, chat);
    wire_join_channel(ui, chat);
    wire_composer(ui, chat, emoji_registry);
    wire_message_actions(ui, chat);
    wire_blocked_users(ui, chat);
    {
        let ui_weak = ui.as_weak();
        ui.on_copy_text(move |txt| {
            if let Some(ui) = ui_weak.upgrade() {
                let preview = txt.as_str();
                let short = if preview.len() > 24 {
                    &preview[..24]
                } else {
                    preview
                };
                show_toast(&ui, "info", "Key on screen", short);
            }
        });
    }
}

#[inline(never)]
fn wire_blocked_users(ui: &MetisMeshWindow, chat: &ChatCells) {
    let ui_weak = ui.as_weak();
    let blocked_senders = chat.blocked_senders.clone();
    ui.on_unblock_user(move |name| {
        let Some(ui) = ui_weak.upgrade() else { return };
        let target = String::from(name.as_str());
        let key = metis_mesh_core::settings::sender_block_key(&target);
        {
            let mut blocked = blocked_senders.borrow_mut();
            blocked.retain(|b| metis_mesh_core::settings::sender_block_key(b) != key);
            sync_blocked_users_ui(&ui, &blocked);
        }
        show_toast(&ui, "info", "Sender Unblocked", &target);
    });
}

#[inline(never)]
fn wire_conversations(ui: &MetisMeshWindow, chat: &ChatCells) {
    {
        let ui_weak = ui.as_weak();
        let public_messages = chat.public_messages.clone();
        let extra_channels = chat.extra_channels.clone();
        let public_visible_limit = chat.public_visible_limit.clone();
        let public_unread = chat.public_unread.clone();
        let mention_unread = chat.mention_unread.clone();
        ui.on_open_conversation(move |conv_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.set_conv_mute_messages(csv_contains_id(ui.get_muted_convs_csv().as_str(), conv_id));
            ui.set_conv_mute_mentions(csv_contains_id(
                ui.get_muted_mentions_csv().as_str(),
                conv_id,
            ));
            if conv_id == 0 {
                public_visible_limit.set(DEFAULT_VISIBLE_MESSAGES);
                public_unread.set(0);
                mention_unread.set(0);
                ui.set_open_conversation_id(0);
                ui.set_open_conversation_title(SharedString::from("#Public"));
                ui.set_open_conversation_scope(SharedString::from("Flood"));
                let hex = ChannelSecret::public().to_hex();
                apply_channel_share(&ui, "#Public", &hex, false);
                sync_public_messages_to_ui(
                    &ui,
                    &public_messages.borrow(),
                    public_visible_limit.get(),
                );
                refresh_conversations_from_public(&ui, &public_messages, &extra_channels, 0);
                ui.set_unread_mentions(0);
                ui.set_latest_rx_source(SharedString::new());
                ui.set_latest_rx_sender(SharedString::new());
                ui.set_latest_rx_body(SharedString::new());
                ui.set_latest_rx_count(0);
            } else {
                let found = {
                    let mut chs = extra_channels.borrow_mut();
                    match chs.iter_mut().find(|c| c.id == conv_id) {
                        Some(ch) => {
                            ch.unread = 0;
                            ui.set_open_conversation_id(ch.id);
                            ui.set_open_conversation_title(SharedString::from(ch.name.as_str()));
                            ui.set_open_conversation_scope(channel_scope_label(
                                ch.is_private,
                                &ch.region,
                            ));
                            let hex = ch.secret.to_hex();
                            apply_channel_share(&ui, &ch.name, &hex, ch.is_private);
                            sync_public_messages_to_ui(&ui, &ch.messages, DEFAULT_VISIBLE_MESSAGES);
                            true
                        }
                        None => false,
                    }
                };
                if found {
                    refresh_conversations_from_public(
                        &ui,
                        &public_messages,
                        &extra_channels,
                        public_unread.get(),
                    );
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let public_messages = chat.public_messages.clone();
        let public_visible_limit = chat.public_visible_limit.clone();
        ui.on_load_older_messages(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_open_conversation_id() == 0 {
                    let next_lim = public_visible_limit.get().saturating_add(20).min(64);
                    public_visible_limit.set(next_lim);
                    sync_public_messages_to_ui(&ui, &public_messages.borrow(), next_lim);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_toggle_conv_mute(move |conv_id, muted| {
            if let Some(ui) = ui_weak.upgrade() {
                let updated = csv_set_id(ui.get_muted_convs_csv().as_str(), conv_id, muted);
                ui.set_muted_convs_csv(SharedString::from(updated.as_str()));
                ui.set_conv_mute_messages(muted);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_toggle_conv_mute_mentions(move |conv_id, muted| {
            if let Some(ui) = ui_weak.upgrade() {
                let updated = csv_set_id(ui.get_muted_mentions_csv().as_str(), conv_id, muted);
                ui.set_muted_mentions_csv(SharedString::from(updated.as_str()));
                ui.set_conv_mute_mentions(muted);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_close_conversation(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_open_conversation_id(-1);
            }
        });
    }
    // Channel / DM Settings overlay actions: mark_read, delete_history, reset_path.
    {
        let ui_weak = ui.as_weak();
        let public_unread = chat.public_unread.clone();
        let pending_clear_history = chat.pending_clear_history.clone();
        let extra_channels = chat.extra_channels.clone();
        let channels_dirty = chat.channels_dirty.clone();
        let public_messages = chat.public_messages.clone();
        ui.on_conv_action(move |conv_id, action| {
            let Some(ui) = ui_weak.upgrade() else { return };
            match action.as_str() {
                "mark_read" => {
                    if conv_id == 0 {
                        public_unread.set(0);
                        ui.set_unread_channels(0);
                    } else if let Some(ch) = extra_channels.borrow_mut().iter_mut().find(|c| c.id == conv_id) {
                        ch.unread = 0;
                    }
                }
                "delete_history" => {
                    if conv_id == 0 {
                        pending_clear_history.set(true);
                    } else if let Some(ch) = extra_channels.borrow_mut().iter_mut().find(|c| c.id == conv_id) {
                        ch.messages.clear();
                    }
                }
                "reset_path" => {
                    show_toast(&ui, "info", "Path Reset", "Will auto-discover on next TX");
                }
                other if other.starts_with("scope:") => {
                    let scope = other.trim_start_matches("scope:");
                    let stored = if scope.is_empty() || scope.eq_ignore_ascii_case("Default") {
                        String::new()
                    } else {
                        String::from(scope)
                    };
                    if conv_id != 0 {
                        if let Some(ch) = extra_channels.borrow_mut().iter_mut().find(|c| c.id == conv_id) {
                            ch.region = stored.clone();
                            ui.set_open_conversation_scope(channel_scope_label(
                                ch.is_private,
                                &ch.region,
                            ));
                        }
                        channels_dirty.set(true);
                    } else {
                        ui.set_open_conversation_scope(if stored.is_empty() {
                            SharedString::from("Flood")
                        } else {
                            SharedString::from(stored.as_str())
                        });
                    }
                    refresh_conversations_from_public(
                        &ui,
                        &public_messages,
                        &extra_channels,
                        public_unread.get(),
                    );
                }
                _ => {}
            }
        });
    }
    // Swipe-delete or "Remove Channel": clears #Public history, or removes user-joined channels.
    {
        let ui_weak = ui.as_weak();
        let extra_channels = chat.extra_channels.clone();
        let channels_dirty = chat.channels_dirty.clone();
        let public_messages = chat.public_messages.clone();
        let public_unread = chat.public_unread.clone();
        ui.on_delete_conversation(move |conv_id| {
            if conv_id == 0 {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_public_channel_visible(false);
                    if ui.get_open_conversation_id() == 0 {
                        ui.set_open_conversation_id(-1);
                    }
                    refresh_conversations_from_public(
                        &ui,
                        &public_messages,
                        &extra_channels,
                        public_unread.get(),
                    );
                    show_toast(&ui, "info", "#Public Hidden", "Join #Public to restore");
                }
                return;
            }
            extra_channels.borrow_mut().retain(|c| c.id != conv_id);
            channels_dirty.set(true);
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_open_conversation_id() == conv_id {
                    ui.set_open_conversation_id(-1);
                }
                refresh_conversations_from_public(
                    &ui,
                    &public_messages,
                    &extra_channels,
                    public_unread.get(),
                );
            }
        });
    }
}

/// Join / Create Channel from the `+` button in the Channels inbox.
#[inline(never)]
fn wire_join_channel(ui: &MetisMeshWindow, chat: &ChatCells) {
    let ui_weak = ui.as_weak();
    let public_messages = chat.public_messages.clone();
    let public_unread = chat.public_unread.clone();
    let extra_channels = chat.extra_channels.clone();
    let next_channel_id = chat.next_channel_id.clone();
    let channels_dirty = chat.channels_dirty.clone();
    ui.on_join_channel(move |raw_name, is_private, secret_hex| {
        let Some(ui) = ui_weak.upgrade() else { return };
        let trimmed = raw_name.trim();
        let secret_trim = secret_hex.trim();
        // Private join: "Name:32hexkey" may live in the name box or the key box.
        let (raw_title, inline_hex) = if is_private {
            if let Some((n, k)) = trimmed.split_once(':') {
                if ChannelSecret::from_hex(k.trim()).is_some() {
                    (n.trim(), k.trim())
                } else if let Some((n2, k2)) = secret_trim.split_once(':') {
                    if ChannelSecret::from_hex(k2.trim()).is_some() {
                        (if trimmed.is_empty() { n2.trim() } else { trimmed }, k2.trim())
                    } else {
                        (trimmed, secret_trim)
                    }
                } else {
                    (trimmed, secret_trim)
                }
            } else if let Some((n, k)) = secret_trim.split_once(':') {
                if ChannelSecret::from_hex(k.trim()).is_some() {
                    (if trimmed.is_empty() { n.trim() } else { trimmed }, k.trim())
                } else {
                    (trimmed, secret_trim)
                }
            } else {
                (trimmed, secret_trim)
            }
        } else {
            (trimmed, "")
        };
        if raw_title.is_empty() && !raw_title.eq_ignore_ascii_case("#public") {
            show_toast(&ui, "error", "Channel Name", "Enter a channel name.");
            return;
        }
        let name = if !is_private && !raw_title.starts_with('#') {
            format!("#{raw_title}")
        } else {
            String::from(raw_title)
        };
        if name.eq_ignore_ascii_case("#public") {
            let already = ui.get_public_channel_visible();
            ui.set_public_channel_visible(true);
            refresh_conversations_from_public(
                &ui,
                &public_messages,
                &extra_channels,
                public_unread.get(),
            );
            if already {
                show_toast(&ui, "info", "#Public", "Already in #Public");
            } else {
                show_toast(&ui, "success", "#Public", "Restored");
            }
            ui.invoke_open_conversation(0);
            return;
        }
        let existing_id = extra_channels
            .borrow()
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(&name))
            .map(|c| c.id);
        if let Some(existing_id) = existing_id {
            show_toast(&ui, "info", "Channel", &format!("Already in {name}"));
            ui.invoke_open_conversation(existing_id);
            return;
        }
        let secret = if !is_private {
            ChannelSecret::from_hashtag(&name)
        } else if inline_hex.is_empty() {
            // Fresh private channel: 128-bit HW RNG (ADC-backed; see hw_rng).
            let mut raw = [0u8; 16];
            crate::hw_rng::fill_bytes(&mut raw);
            ChannelSecret(raw)
        } else {
            match ChannelSecret::from_hex(inline_hex) {
                Some(s) => s,
                None => {
                    show_toast(&ui, "error", "Invalid Key", "Private key must be 32 hex chars.");
                    return;
                }
            }
        };
        let id = next_channel_id.get();
        next_channel_id.set(id + 1);
        extra_channels.borrow_mut().push(ExtraChannel {
            id,
            name: name.clone(),
            secret,
            is_private,
            region: String::new(),
            messages: Vec::new(),
            unread: 0,
        });
        channels_dirty.set(true);
        refresh_conversations_from_public(
            &ui,
            &public_messages,
            &extra_channels,
            public_unread.get(),
        );
        show_toast(
            &ui,
            "success",
            if is_private { "Private Channel" } else { "Channel Joined" },
            &name,
        );
        ui.invoke_open_conversation(id);
    });
}

#[inline(never)]
fn wire_composer(ui: &MetisMeshWindow, chat: &ChatCells, emoji_registry: &Rc<RefCell<EmojiRegistry>>) {
    {
        let ui_weak = ui.as_weak();
        let emoji_registry = emoji_registry.clone();
        ui.on_composer_text_changed(move |text| {
            if let Some(ui) = ui_weak.upgrade() {
                let reg = emoji_registry.borrow();
                ui.set_composer_runs(reg.composer_runs_model(reg.to_composer_runs(text.as_str())));
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let emoji_registry = emoji_registry.clone();
        ui.on_select_emoji_category(move |cat| {
            if let Some(ui) = ui_weak.upgrade() {
                let entries = emoji_registry.borrow().picker_entries(cat);
                ui.set_emoji_picker_items(ModelRc::new(VecModel::from(entries)));
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let emoji_registry = emoji_registry.clone();
        let pending_chat_tx = chat.pending_chat_tx.clone();
        ui.on_send_message(move |text| {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                *pending_chat_tx.borrow_mut() = Some(String::from(trimmed));
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_composer_runs(emoji_registry.borrow().composer_runs_model(Vec::new()));
            }
        });
    }
}

#[inline(never)]
fn wire_message_actions(ui: &MetisMeshWindow, chat: &ChatCells) {
    // Sent-bubble long-press: populate RX Heard Log overlay for `msg_id`.
    {
        let ui_weak = ui.as_weak();
        let heard_logs = chat.heard_logs.clone();
        let open_heard_msg_id = chat.open_heard_msg_id.clone();
        ui.on_load_heard_log(move |msg_id| {
            open_heard_msg_id.set(msg_id);
            if let Some(ui) = ui_weak.upgrade() {
                let entries = heard_logs
                    .borrow()
                    .iter()
                    .find(|(id, _)| *id == msg_id)
                    .map(|(_, list)| list.clone())
                    .unwrap_or_default();
                ui.set_rx_heard_log(ModelRc::new(VecModel::from(entries)));
            }
        });
    }
    // Message long-press actions: Copy, ACK, Block, Delete.
    {
        let ui_weak = ui.as_weak();
        let public_messages = chat.public_messages.clone();
        let extra_channels = chat.extra_channels.clone();
        let blocked_senders = chat.blocked_senders.clone();
        ui.on_message_action(move |msg_id, action| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let open_id = ui.get_open_conversation_id();
            let refresh_open = |public: &Vec<MessageItem>, extras: &RefCell<Vec<ExtraChannel>>| {
                if open_id == 0 {
                    sync_public_messages_to_ui(&ui, public, DEFAULT_VISIBLE_MESSAGES);
                } else if let Some(ch) = extras.borrow().iter().find(|c| c.id == open_id) {
                    sync_public_messages_to_ui(&ui, &ch.messages, DEFAULT_VISIBLE_MESSAGES);
                }
            };
            match action.as_str() {
                "delete" => {
                    if open_id == 0 {
                        let mut msgs = public_messages.borrow_mut();
                        msgs.retain(|m| m.id != msg_id);
                        refresh_open(&msgs, &extra_channels);
                    } else {
                        let mut chs = extra_channels.borrow_mut();
                        if let Some(ch) = chs.iter_mut().find(|c| c.id == open_id) {
                            ch.messages.retain(|m| m.id != msg_id);
                        }
                        drop(chs);
                        refresh_open(&public_messages.borrow(), &extra_channels);
                    }
                    show_toast(&ui, "info", "Message Deleted", "Removed from thread");
                }
                "copy" => {
                    let preview = public_messages
                        .borrow()
                        .iter()
                        .find(|m| m.id == msg_id)
                        .map(|m| String::from(m.body.as_str()))
                        .or_else(|| {
                            extra_channels.borrow().iter().find_map(|ch| {
                                ch.messages
                                    .iter()
                                    .find(|m| m.id == msg_id)
                                    .map(|m| String::from(m.body.as_str()))
                            })
                        })
                        .unwrap_or_default();
                    show_toast(&ui, "info", "Copied", &preview);
                }
                "ack" => {
                    let mut msgs = public_messages.borrow_mut();
                    let mut found = false;
                    if let Some(m) = msgs.iter_mut().find(|m| m.id == msg_id) {
                        m.status = SharedString::from("ACKed");
                        found = true;
                    }
                    drop(msgs);
                    if !found {
                        let mut chs = extra_channels.borrow_mut();
                        if let Some(m) = chs
                            .iter_mut()
                            .flat_map(|c| c.messages.iter_mut())
                            .find(|m| m.id == msg_id)
                        {
                            m.status = SharedString::from("ACKed");
                        }
                    }
                    refresh_open(&public_messages.borrow(), &extra_channels);
                    show_toast(&ui, "success", "Marked ACK", "Message acknowledged");
                }
                "block" => {
                    let find_raw = |public: &Vec<MessageItem>, extras: &RefCell<Vec<ExtraChannel>>| {
                        if let Some(m) = public.iter().find(|m| m.id == msg_id) {
                            let raw = m.sender_raw.as_str();
                            return Some(if raw.is_empty() {
                                String::from(m.sender_name.as_str())
                            } else {
                                String::from(raw)
                            });
                        }
                        for ch in extras.borrow().iter() {
                            if let Some(m) = ch.messages.iter().find(|m| m.id == msg_id) {
                                let raw = m.sender_raw.as_str();
                                return Some(if raw.is_empty() {
                                    String::from(m.sender_name.as_str())
                                } else {
                                    String::from(raw)
                                });
                            }
                        }
                        None
                    };
                    if let Some(name) = find_raw(&public_messages.borrow(), &extra_channels) {
                        let added = block_sender_name(&ui, &blocked_senders, &name);
                        // Always purge — even when already on the list (display-name mismatch).
                        purge_blocked_messages(
                            &public_messages,
                            &extra_channels,
                            &blocked_senders.borrow(),
                        );
                        refresh_open(&public_messages.borrow(), &extra_channels);
                        if added {
                            show_toast(&ui, "warn", "Sender Blocked", &name);
                        } else if is_blocked_sender(&blocked_senders.borrow(), &name) {
                            show_toast(&ui, "warn", "Sender Blocked", &name);
                        }
                    }
                }
                _ => {}
            }
        });
    }
    // Inline shared contact chip (`[ + Add <Name> ]`).
    {
        let pending_save_shared = chat.pending_save_shared.clone();
        ui.on_save_shared_contact(move |msg_id, name, key| {
            let name = name.trim();
            let key = key.trim();
            if !name.is_empty() || !key.is_empty() {
                *pending_save_shared.borrow_mut() =
                    Some((msg_id, String::from(name), String::from(key)));
            }
        });
    }
}
