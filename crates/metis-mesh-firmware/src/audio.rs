//! I2S speaker driver for alert chimes and key clicks (MAX98357A amp).
//!
//! Wiring (see `board.rs`): WS = GPIO5, BCK = GPIO7, DOUT = GPIO6, I2S0 on DMA channel 1.
//! The amp has no enable line on this board, so it is always on; with no data the I2S
//! clock is idle and the speaker is silent.
//!
//! Flow: the UI calls [`play`] from any context. It checks the current settings (DND,
//! volume, per-sound toggles) and drops the cue into a bounded queue without blocking. The
//! [`audio_task`] renders each cue with `metis_mesh_core::audio::Player` and streams it by DMA.

use core::cell::Cell;

use embassy_sync::{
    blocking_mutex::{raw::CriticalSectionRawMutex, Mutex},
    channel::Channel,
};
use esp_hal::{dma::DmaTxBuf, i2s::master::I2sTx, Async};
use esp_println::println;
use metis_mesh_core::audio::{AudioPrefs, Cue, Player, Request, CHANNELS};

/// Frames per DMA write. 256 frames of stereo 16-bit is 1 KB, about 16 ms at 16 kHz.
const FRAMES_PER_WRITE: usize = 256;
pub const WRITE_BYTES: usize = FRAMES_PER_WRITE * CHANNELS * 2;

/// Cues waiting for the DMA task. A full queue drops new cues: a chime is never worth
/// blocking the render loop for.
static REQUESTS: Channel<CriticalSectionRawMutex, Request, 8> = Channel::new();

/// Settings that gate playback. `None` until the first settings snapshot, so nothing sounds
/// before the user's preferences are known.
static PREFS: Mutex<CriticalSectionRawMutex, Cell<Option<AudioPrefs>>> =
    Mutex::new(Cell::new(None));

/// Publishes the current audio preferences. Called from the settings tick.
pub fn set_prefs(prefs: AudioPrefs) {
    PREFS.lock(|cell| cell.set(Some(prefs)));
}

/// Queues a cue if the current settings allow it. Never blocks. Returns whether it was queued.
pub fn play(cue: Cue) -> bool {
    let Some(prefs) = PREFS.lock(|cell| cell.get()) else {
        return false;
    };
    if !prefs.allows(cue) {
        return false;
    }
    REQUESTS
        .try_send(Request {
            cue,
            volume: prefs.volume,
        })
        .is_ok()
}

/// Owns the I2S transmitter and plays queued cues one after another.
///
/// `dma` is the DMA-visible (internal RAM) buffer the transmitter streams from. esp-hal 1.x moves
/// the transmitter into each transfer and hands it back on completion, so both are threaded
/// through the loop explicitly.
#[embassy_executor::task]
pub async fn audio_task(mut tx: I2sTx<'static, Async>, mut dma: DmaTxBuf) {
    loop {
        let request = REQUESTS.receive().await;
        let mut player = Player::new(request);
        while !player.is_done() {
            player.fill_le_bytes(dma.as_mut_slice());
            match tx.write(dma) {
                Ok(transfer) => {
                    let (result, returned_tx, returned_dma) = transfer.wait_async().await;
                    tx = returned_tx;
                    dma = returned_dma;
                    if let Err(e) = result {
                        // Drop the rest of this cue. The next one starts from a clean state.
                        println!("Metis Mesh OS: audio DMA write failed ({:?})", e);
                        break;
                    }
                }
                Err((e, returned_tx, returned_dma)) => {
                    println!("Metis Mesh OS: audio DMA start failed ({:?})", e);
                    tx = returned_tx;
                    dma = returned_dma;
                    break;
                }
            }
        }
    }
}
