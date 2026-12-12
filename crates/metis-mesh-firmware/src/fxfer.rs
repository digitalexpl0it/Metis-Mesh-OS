//! Framework BLE file-xfer engine (`perm::BLE_XFER`, API v2.3).
//!
//! Host owns consent (Banner Accept/Decline + 30 s auto-decline). Apps only
//! drive scan/recv/send/path via FXFER_* syscalls.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;

use embassy_time::{Duration, Instant};
use metis_mesh_core::fxfer::{
    decode_chunk, decode_ctrl, encode_ctrl, file_sha256, sanitize_xfer_relpath, FxferCtrl,
    FxferOffer, STATE_DONE, STATE_ERROR, STATE_IDLE, STATE_OFFERING, STATE_RECEIVING,
    STATE_RECV_PENDING, STATE_SCANNING, STATE_SENDING, FXFER_MAX_FILE,
    FXFER_NACK_BAD, FXFER_NACK_IO, FXFER_NACK_NOSD, FXFER_NACK_TOO_LARGE,
};
use metis_mesh_ui::MetisMeshWindow;

use crate::sd::SdService;
use crate::{show_toast, wireless};

const CONSENT_SECS: u64 = 30;

#[derive(Default)]
pub struct FxferEvents {
    pub enable_bt: Cell<bool>,
    pub scan: Cell<bool>,
    pub recv_start: Cell<bool>,
    pub recv_stop: Cell<bool>,
    pub cancel: Cell<bool>,
    pub send_to: Cell<Option<i32>>,
    pub set_path: Cell<Option<String>>,
    /// Host Banner Accept/Decline (not bytecode).
    pub consent: Cell<Option<bool>>,
}

#[derive(Default)]
pub struct FxferState {
    pub status: String,
    pub state: i32,
    pub pct: i32,
    pub bytes: i32,
    pub bt_on: bool,
    pub consent_pending: bool,
    pub file_name: String,
    pub last_error: String,
    pub peers: Vec<wireless::FxferPeer>,
    pub path: String,
    pub app_id: String,
    /// Pending offer awaiting host consent.
    pending_offer: Option<(FxferOffer, Instant, [u8; 6], bool)>,
    /// Receive buffer while streaming.
    recv_buf: Vec<u8>,
    expect_seq: u16,
    expect_sha: [u8; 32],
    expect_size: u32,
}

impl FxferState {
    pub fn snapshot_for_host(&self) -> Snapshot {
        Snapshot {
            state: self.state,
            pct: self.pct,
            bytes: self.bytes,
            peer_count: self.peers.len() as i32,
            bt_on: self.bt_on,
            consent_pending: self.consent_pending,
            status: self.status.clone(),
            file_name: self.file_name.clone(),
            last_error: self.last_error.clone(),
            peer_names: self.peers.iter().map(|p| p.name.clone()).collect(),
        }
    }
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub state: i32,
    pub pct: i32,
    pub bytes: i32,
    pub peer_count: i32,
    pub bt_on: bool,
    pub consent_pending: bool,
    pub status: String,
    pub file_name: String,
    pub last_error: String,
    pub peer_names: Vec<String>,
}

fn err(st: &mut FxferState, msg: &str) {
    st.state = STATE_ERROR;
    st.last_error = String::from(msg);
    st.status = String::from(msg);
    st.consent_pending = false;
}

/// Drain UI intents + advance timers. Call from the main loop when a BLE_XFER app runs.
#[inline(never)]
pub fn pump(
    st: &mut FxferState,
    ev: &FxferEvents,
    ui: &MetisMeshWindow,
    sd: &mut Option<SdService<'_, '_>>,
    app_id: &str,
    bt_on: bool,
) {
    st.app_id = String::from(app_id);
    st.bt_on = bt_on;

    if ev.enable_bt.take() {
        wireless::send_cmd(wireless::WirelessCmd::SetBtEnabled {
            enabled: true,
            companion_ble: true,
            device_name: String::from(ui.get_node_name().as_str()),
        });
        st.status = String::from("Enabling Bluetooth…");
    }
    if ev.scan.take() {
        st.state = STATE_SCANNING;
        st.status = String::from("Scanning…");
        wireless::send_cmd(wireless::WirelessCmd::FxferScanReceivers);
    }
    if ev.recv_start.take() {
        if !bt_on {
            err(st, "Turn Bluetooth on first");
        } else {
            st.state = STATE_IDLE;
            st.status = String::from("Advertising — waiting for a file");
            wireless::send_cmd(wireless::WirelessCmd::FxferReceiveStart);
        }
    }
    if ev.recv_stop.take() {
        wireless::send_cmd(wireless::WirelessCmd::FxferReceiveStop);
        st.status = String::from("Receive stopped");
        st.state = STATE_IDLE;
        clear_pending(st);
    }
    if ev.cancel.take() {
        wireless::send_cmd(wireless::WirelessCmd::FxferCancel);
        clear_pending(st);
        st.state = STATE_IDLE;
        st.status = String::from("Cancelled");
        st.pct = 0;
        st.bytes = 0;
    }
    if let Some(path) = ev.set_path.take() {
        match sanitize_xfer_relpath(&path) {
            Some(p) => {
                st.path = p;
                st.status = format!("Path {}", st.path);
            }
            None => err(st, "Bad path"),
        }
    }
    if let Some(idx) = ev.send_to.take() {
        start_send(st, sd, idx);
    }
    if let Some(accept) = ev.consent.take() {
        on_consent(st, sd, ui, accept);
    }

    // 30 s auto-decline.
    if let Some((offer, since, _, _)) = st.pending_offer.as_ref() {
        if since.elapsed() >= Duration::from_secs(CONSENT_SECS) {
            let name = offer.name.clone();
            wireless::send_cmd(wireless::WirelessCmd::FxferDecision(false));
            clear_pending(st);
            st.state = STATE_IDLE;
            st.status = format!("Missed file {name} (no answer in 30 s)");
            show_toast(ui, "info", "File Transfer", "Timed out — declined");
        }
    }
}

fn clear_pending(st: &mut FxferState) {
    st.pending_offer = None;
    st.consent_pending = false;
    st.recv_buf.clear();
    st.expect_seq = 0;
}

fn start_send(st: &mut FxferState, sd: &mut Option<SdService<'_, '_>>, idx: i32) {
    let Some(peer) = st.peers.get(idx as usize).cloned() else {
        err(st, "Unknown peer");
        return;
    };
    if st.path.is_empty() {
        err(st, "Set path first");
        return;
    }
    let Some(sd) = sd.as_mut() else {
        err(st, "No SD card");
        return;
    };
    if !sd.is_mounted() {
        err(st, "No SD card");
        return;
    }
    let rel = format!("APPS_DATA/{}/xfer/{}", st.app_id, st.path);
    let bytes = match sd.read_file(&rel) {
        Ok(Some(b)) => b,
        Ok(None) | Err(_) => {
            err(st, "Could not read file");
            return;
        }
    };
    if bytes.is_empty() || bytes.len() as u32 > FXFER_MAX_FILE {
        err(st, "File size invalid");
        return;
    }
    st.state = STATE_OFFERING;
    st.file_name = st.path.clone();
    st.bytes = 0;
    st.pct = 0;
    st.status = format!("Sending {}…", st.file_name);
    wireless::send_cmd(wireless::WirelessCmd::FxferSendFile {
        addr: peer.addr,
        random: peer.random,
        file: bytes,
        name: st.file_name.clone(),
    });
}

fn on_consent(
    st: &mut FxferState,
    sd: &mut Option<SdService<'_, '_>>,
    ui: &MetisMeshWindow,
    accept: bool,
) {
    let Some((offer, _, _, _)) = st.pending_offer.take() else {
        return;
    };
    st.consent_pending = false;
    if !accept {
        wireless::send_cmd(wireless::WirelessCmd::FxferDecision(false));
        st.state = STATE_IDLE;
        st.status = String::from("Declined");
        show_toast(ui, "info", "File Transfer", "Declined");
        return;
    }
    let Some(svc) = sd.as_mut() else {
        wireless::send_cmd(wireless::WirelessCmd::FxferNotifyCtrl(encode_ctrl(
            &FxferCtrl::Nack {
                reason: FXFER_NACK_NOSD,
            },
        )));
        err(st, "No SD card");
        return;
    };
    if !svc.is_mounted() {
        wireless::send_cmd(wireless::WirelessCmd::FxferNotifyCtrl(encode_ctrl(
            &FxferCtrl::Nack {
                reason: FXFER_NACK_NOSD,
            },
        )));
        err(st, "No SD card");
        return;
    }
    if offer.size > FXFER_MAX_FILE {
        wireless::send_cmd(wireless::WirelessCmd::FxferNotifyCtrl(encode_ctrl(
            &FxferCtrl::Nack {
                reason: FXFER_NACK_TOO_LARGE,
            },
        )));
        err(st, "File too large");
        return;
    }
    // Ensure directory exists by writing nothing yet — open buffer in RAM.
    st.recv_buf.clear();
    st.recv_buf.reserve(offer.size as usize);
    st.expect_seq = 0;
    st.expect_sha = offer.sha256;
    st.expect_size = offer.size;
    st.file_name = offer.name.clone();
    st.state = STATE_RECEIVING;
    st.status = format!("Receiving {}…", offer.name);
    st.pct = 0;
    st.bytes = 0;
    wireless::send_cmd(wireless::WirelessCmd::FxferDecision(true));
    show_toast(ui, "info", "File Transfer", "Accepted — receiving");
}

/// Handle wireless events for file xfer.
#[inline(never)]
pub fn handle_event(
    st: &mut FxferState,
    ev: wireless::WirelessEvent,
    ui: &MetisMeshWindow,
    sd: &mut Option<SdService<'_, '_>>,
) -> bool {
    match ev {
        wireless::WirelessEvent::FxferPeers(peers) => {
            st.peers = peers;
            st.state = STATE_IDLE;
            st.status = format!("{} receiver(s)", st.peers.len());
            true
        }
        wireless::WirelessEvent::FxferState(s) => {
            st.status = s;
            if st.status.contains("Sending") {
                st.state = STATE_SENDING;
            }
            true
        }
        wireless::WirelessEvent::FxferSendResult(ok, msg) => {
            st.status = msg.clone();
            st.state = if ok { STATE_DONE } else { STATE_ERROR };
            if ok {
                st.pct = 100;
                show_toast(ui, "ok", "File Transfer", "Sent");
            } else {
                st.last_error = msg;
                show_toast(ui, "error", "File Transfer", "Send failed");
            }
            true
        }
        wireless::WirelessEvent::FxferCtrlIncoming(frame, addr, random) => {
            on_ctrl(st, ui, sd, &frame, addr, random);
            true
        }
        wireless::WirelessEvent::FxferChunkIncoming(frame) => {
            on_chunk(st, &frame);
            true
        }
        _ => false,
    }
}

fn on_ctrl(
    st: &mut FxferState,
    ui: &MetisMeshWindow,
    sd: &mut Option<SdService<'_, '_>>,
    frame: &[u8],
    addr: [u8; 6],
    random: bool,
) {
    match decode_ctrl(frame) {
        Some(FxferCtrl::Offer(offer)) => {
            st.pending_offer = Some((offer.clone(), Instant::now(), addr, random));
            st.consent_pending = true;
            st.state = STATE_RECV_PENDING;
            st.file_name = offer.name.clone();
            st.status = format!(
                "Accept file {} ({} KiB)?",
                offer.name,
                offer.size.div_ceil(1024)
            );
            show_toast(
                ui,
                "info",
                "Incoming File",
                &format!("{} — Accept or Decline", offer.name),
            );
        }
        Some(FxferCtrl::Done { ok }) if st.state == STATE_RECEIVING => {
            finish_recv(st, ui, sd, ok);
        }
        Some(FxferCtrl::Cancel { .. }) => {
            clear_pending(st);
            st.state = STATE_IDLE;
            st.status = String::from("Peer cancelled");
        }
        Some(FxferCtrl::Nack { .. }) => {
            err(st, "Peer NACK");
        }
        _ => {}
    }
}

fn on_chunk(st: &mut FxferState, frame: &[u8]) {
    if st.state != STATE_RECEIVING {
        return;
    }
    let Some((seq, data)) = decode_chunk(frame) else {
        wireless::send_cmd(wireless::WirelessCmd::FxferNotifyCtrl(encode_ctrl(
            &FxferCtrl::Nack {
                reason: FXFER_NACK_BAD,
            },
        )));
        err(st, "Bad chunk");
        return;
    };
    if seq != st.expect_seq {
        wireless::send_cmd(wireless::WirelessCmd::FxferNotifyCtrl(encode_ctrl(
            &FxferCtrl::Nack {
                reason: FXFER_NACK_BAD,
            },
        )));
        err(st, "Seq mismatch");
        return;
    }
    if st.recv_buf.len() + data.len() > st.expect_size as usize {
        wireless::send_cmd(wireless::WirelessCmd::FxferNotifyCtrl(encode_ctrl(
            &FxferCtrl::Nack {
                reason: FXFER_NACK_TOO_LARGE,
            },
        )));
        err(st, "Overflow");
        return;
    }
    st.recv_buf.extend_from_slice(data);
    st.expect_seq = st.expect_seq.wrapping_add(1);
    st.bytes = st.recv_buf.len() as i32;
    st.pct = if st.expect_size == 0 {
        0
    } else {
        ((st.recv_buf.len() as u64) * 100 / u64::from(st.expect_size)) as i32
    };
    st.status = format!("Receiving… {}%", st.pct);
    wireless::send_cmd(wireless::WirelessCmd::FxferNotifyCtrl(encode_ctrl(
        &FxferCtrl::Ack {
            next_seq: st.expect_seq,
        },
    )));
}

fn finish_recv(
    st: &mut FxferState,
    ui: &MetisMeshWindow,
    sd: &mut Option<SdService<'_, '_>>,
    peer_ok: bool,
) {
    if !peer_ok || st.recv_buf.len() as u32 != st.expect_size {
        wireless::send_cmd(wireless::WirelessCmd::FxferNotifyCtrl(encode_ctrl(
            &FxferCtrl::Done { ok: false },
        )));
        err(st, "Incomplete file");
        return;
    }
    if file_sha256(&st.recv_buf) != st.expect_sha {
        wireless::send_cmd(wireless::WirelessCmd::FxferNotifyCtrl(encode_ctrl(
            &FxferCtrl::Done { ok: false },
        )));
        err(st, "Checksum mismatch");
        return;
    }
    let Some(svc) = sd.as_mut() else {
        wireless::send_cmd(wireless::WirelessCmd::FxferNotifyCtrl(encode_ctrl(
            &FxferCtrl::Nack {
                reason: FXFER_NACK_NOSD,
            },
        )));
        err(st, "No SD card");
        return;
    };
    let name = if st.file_name.is_empty() {
        String::from("recv.bin")
    } else {
        st.file_name.clone()
    };
    let rel = format!("APPS_DATA/{}/xfer/{}", st.app_id, name);
    // Best-effort mkdir: write_file creates path when possible.
    if svc.write_file(&rel, &st.recv_buf).is_err() {
        wireless::send_cmd(wireless::WirelessCmd::FxferNotifyCtrl(encode_ctrl(
            &FxferCtrl::Nack {
                reason: FXFER_NACK_IO,
            },
        )));
        err(st, "SD write failed");
        return;
    }
    wireless::send_cmd(wireless::WirelessCmd::FxferNotifyCtrl(encode_ctrl(
        &FxferCtrl::Done { ok: true },
    )));
    st.state = STATE_DONE;
    st.pct = 100;
    st.status = format!("Saved {name}");
    st.recv_buf.clear();
    show_toast(ui, "ok", "File Transfer", &format!("Saved {name}"));
}
