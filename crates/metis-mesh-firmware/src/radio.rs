//! Bare-metal SX1262 LoRa transceiver driver over the shared SPI2 bus.
//!
//! LILYGO T-Deck Plus pinout:
//! - `CS`   = `GPIO9`  (active LOW)
//! - `BUSY` = `GPIO13` (HIGH while SX1262 is processing a command)
//! - `RST`  = `GPIO17` (active LOW hardware reset)
//! - `DIO1` = `GPIO45` (HIGH when any enabled IRQ flag is asserted)
//! - 1.8 V TCXO powered via SX1262 `DIO3` (`SetDio3AsTcxoCtrl`)
//! - RF antenna switch controlled by SX1262 `DIO2` (`SetDio2AsRfSwitchCtrl`)
//!
//! Bus sharing: every SPI transaction drops SPI2 to 8 MHz (SX1262 limit is 16 MHz)
//! and restores 40 MHz for the ST7789 LCD before returning.

use embassy_time::{Duration, Instant};
use esp_hal::{
    delay::Delay,
    gpio::{Event, Input, Output},
    spi::master::Config as SpiConfig,
    time::Rate,
};
use esp_println::println;
use metis_mesh_core::meshcore::{DedupCache, Packet, RadioConfig};
use metis_mesh_core::rf_diag::{is_valid_sample, NoiseFloorEstimator, LBT_MARGIN_DB};

use crate::power::{self, ListenMode};
use crate::sd::SharedSpi;

const RADIO_HZ: u32 = 8_000_000;
const LCD_HZ: u32 = 40_000_000;

// SX1262 opcodes
const OP_SET_STANDBY: u8 = 0x80;
const OP_SET_TX: u8 = 0x83;
const OP_SET_RX: u8 = 0x82;
const OP_SET_RX_DUTY_CYCLE: u8 = 0x94;
const OP_SET_PACKET_TYPE: u8 = 0x8A;
const OP_SET_RF_FREQUENCY: u8 = 0x86;
const OP_SET_PA_CONFIG: u8 = 0x95;
const OP_SET_TX_PARAMS: u8 = 0x8E;
const OP_SET_BUFFER_BASE_ADDRESS: u8 = 0x8F;
const OP_SET_MODULATION_PARAMS: u8 = 0x8B;
const OP_SET_PACKET_PARAMS: u8 = 0x8C;
const OP_SET_DIO_IRQ_PARAMS: u8 = 0x08;
const OP_GET_IRQ_STATUS: u8 = 0x12;
const OP_CLEAR_IRQ_STATUS: u8 = 0x02;
const OP_SET_DIO2_AS_RF_SWITCH: u8 = 0x9D;
const OP_SET_DIO3_AS_TCXO_CTRL: u8 = 0x97;
const OP_CALIBRATE: u8 = 0x89;
const OP_CALIBRATE_IMAGE: u8 = 0x98;
const OP_SET_REGULATOR_MODE: u8 = 0x96;
const OP_WRITE_REGISTER: u8 = 0x0D;
const OP_READ_REGISTER: u8 = 0x1D;
const OP_WRITE_BUFFER: u8 = 0x0E;
const OP_READ_BUFFER: u8 = 0x1E;
const OP_GET_RX_BUFFER_STATUS: u8 = 0x13;
const OP_GET_PACKET_STATUS: u8 = 0x14;
const OP_GET_RSSI_INST: u8 = 0x15;

// IRQ bits
const IRQ_TX_DONE: u16 = 1 << 0;
const IRQ_RX_DONE: u16 = 1 << 1;
const IRQ_CRC_ERR: u16 = 1 << 6;
const IRQ_TIMEOUT: u16 = 1 << 9;
const IRQ_ALL: u16 = 0x03FF;

// Register addresses
const REG_LORA_SYNC_WORD_MSB: u16 = 0x0740;
const REG_OCP_CONFIG: u16 = 0x08E7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadioError {
    BusBusy,
    Spi,
    BusyTimeout,
    NotDetected,
    TxTimeout,
    PayloadTooLong,
    CrcError,
}

/// A received LoRa packet with link quality metrics.
#[derive(Clone, Copy, Debug)]
pub struct RxMeta {
    pub len: usize,
    pub rssi_dbm: i16,
    /// SNR in tenths of a dB (e.g. `+95` = `+9.5 dB`).
    pub snr_x10: i16,
}

pub struct Sx1262Radio<'a, 'b> {
    spi: &'b SharedSpi<'a>,
    cs: Output<'a>,
    busy: Input<'a>,
    #[allow(dead_code)] // kept owned so GPIO17 stays HIGH after reset
    rst: Output<'a>,
    dio1: Input<'a>,
    delay: Delay,
    cfg: RadioConfig,
    last_tx_at: Option<Instant>,
    listen_mode: ListenMode,
    /// Listen-before-talk floor, fed by idle RSSI reads in [`Self::poll_rx`].
    noise: NoiseFloorEstimator,
    /// Idle floor-sample period (`0` = off); RF Doctor raises the rate.
    floor_every_ms: u32,
    last_floor_at: Option<Instant>,
    floor_sample: Option<i16>,
    floor_err_streak: u8,
    /// A packet that finished while TX was pending; delivered by the next poll.
    stash: Option<(alloc::vec::Vec<u8>, RxMeta)>,
    lbt_rng: u32,
    last_lbt: (u16, u32),
}

/// Idle floor-sample period while RF Doctor is closed (feeds LBT only).
pub const FLOOR_SAMPLE_IDLE_MS: u32 = 250;
/// Longest a transmit waits for a busy channel before sending anyway.
const LBT_MAX_WAIT_MS: u32 = 2_000;

impl<'a, 'b> Sx1262Radio<'a, 'b> {
    /// Resets and configures the SX1262 with 1.8 V TCXO (DIO3), DIO2 RF switch, and `cfg`.
    pub fn new(
        spi: &'b SharedSpi<'a>,
        mut cs: Output<'a>,
        busy: Input<'a>,
        mut rst: Output<'a>,
        dio1: Input<'a>,
        delay: Delay,
        cfg: RadioConfig,
    ) -> Result<Self, RadioError> {
        cs.set_high();
        // Hardware reset pulse: LOW 2 ms -> HIGH 10 ms
        rst.set_low();
        delay.delay_millis(2);
        rst.set_high();
        delay.delay_millis(10);

        let mut radio = Self {
            spi,
            cs,
            busy,
            rst,
            dio1,
            delay,
            cfg,
            last_tx_at: None,
            listen_mode: ListenMode::Continuous,
            noise: NoiseFloorEstimator::new(),
            floor_every_ms: FLOOR_SAMPLE_IDLE_MS,
            last_floor_at: None,
            floor_sample: None,
            floor_err_streak: 0,
            stash: None,
            lbt_rng: 0x9E37_79B9,
            last_lbt: (0, 0),
        };

        radio.init_chip()?;
        // DIO1 rising edge wakes light sleep while the idle hook is armed.
        radio.dio1.listen(Event::RisingEdge);
        Ok(radio)
    }

    fn init_chip(&mut self) -> Result<(), RadioError> {
        // 1. Standby RC
        self.write_cmd(OP_SET_STANDBY, &[0x00])?;

        // 2. Verify SPI communication by reading the default LoRa sync word register (0x0740).
        //    On a real SX1262 after reset, 0x0740..0x0741 reads 0x14, 0x24 (never 0x00/0xFF).
        let mut sw = [0u8; 2];
        self.read_reg(REG_LORA_SYNC_WORD_MSB, &mut sw)?;
        if (sw[0] == 0x00 && sw[1] == 0x00) || (sw[0] == 0xFF && sw[1] == 0xFF) {
            return Err(RadioError::NotDetected);
        }

        // 3. Use DC-DC regulator for lower RX/TX power draw.
        self.write_cmd(OP_SET_REGULATOR_MODE, &[0x01])?;

        // 4. Enable 1.8 V TCXO on DIO3 with 5 ms (320 * 15.625 us) startup delay.
        //    0x02 = 1.8 V; timeout = 0x000140 (320 ticks = 5 ms).
        self.write_cmd(OP_SET_DIO3_AS_TCXO_CTRL, &[0x02, 0x00, 0x01, 0x40])?;
        self.delay.delay_millis(10);

        // 5. Re-calibrate all blocks now that TCXO is active.
        self.write_cmd(OP_CALIBRATE, &[0x7F])?;
        self.wait_busy(50)?;

        // 6. Enable DIO2 as automatic RF switch control.
        self.write_cmd(OP_SET_DIO2_AS_RF_SWITCH, &[0x01])?;

        // 7. LoRa packet type (0x01) + buffer base addresses (TX=0x00, RX=0x00).
        self.write_cmd(OP_SET_PACKET_TYPE, &[0x01])?;
        self.write_cmd(OP_SET_BUFFER_BASE_ADDRESS, &[0x00, 0x00])?;

        // 8. Image calibration for the target band + RF frequency + modulation + PA.
        self.apply_config(self.cfg)?;

        // 9. Route RX_DONE, TX_DONE, CRC_ERR, TIMEOUT to DIO1.
        let mask = IRQ_TX_DONE | IRQ_RX_DONE | IRQ_CRC_ERR | IRQ_TIMEOUT;
        let m = mask.to_be_bytes();
        self.write_cmd(OP_SET_DIO_IRQ_PARAMS, &[m[0], m[1], m[0], m[1], 0, 0, 0, 0])?;
        self.clear_irq(IRQ_ALL)?;
        Ok(())
    }

    /// Applies frequency, bandwidth, SF, CR, sync word, and TX power.
    pub fn apply_config(&mut self, cfg: RadioConfig) -> Result<(), RadioError> {
        if cfg.freq_hz != self.cfg.freq_hz || cfg.bw_hz != self.cfg.bw_hz {
            // The floor depends on channel and receive bandwidth; relearn it.
            self.noise = NoiseFloorEstimator::new();
        }
        self.cfg = cfg;
        self.write_cmd(OP_SET_STANDBY, &[0x00])?;

        // Band-specific image calibration (SX1262 datasheet Table 9-2)
        let (cal1, cal2) = if cfg.freq_hz >= 900_000_000 {
            (0xE1, 0xE9) // 902–928 MHz
        } else if cfg.freq_hz >= 850_000_000 {
            (0xD7, 0xDB) // 863–870 MHz
        } else {
            (0x6B, 0x6F) // 430–440 MHz
        };
        self.write_cmd(OP_CALIBRATE_IMAGE, &[cal1, cal2])?;
        self.wait_busy(50)?;

        // RF frequency: rf_freq = freq_hz * 2^25 / 32_000_000
        let rf_freq = (((cfg.freq_hz as u64) << 25) / 32_000_000) as u32;
        self.write_cmd(OP_SET_RF_FREQUENCY, &rf_freq.to_be_bytes())?;

        // SX1262 PA config for up to +22 dBm (paDutyCycle=0x04, hpMax=0x07, deviceSel=0x00, paLut=0x01)
        self.write_cmd(OP_SET_PA_CONFIG, &[0x04, 0x07, 0x00, 0x01])?;
        // Over-current protection = 140 mA (0x38) required for +22 dBm
        self.write_reg(REG_OCP_CONFIG, &[0x38])?;
        let tx_dbm = cfg.tx_dbm.clamp(-9, 22) as u8;
        // Ramp time 0x04 = 200 us
        self.write_cmd(OP_SET_TX_PARAMS, &[tx_dbm, 0x04])?;

        // Modulation params: SF, BW, CR, LDRO
        let sf = cfg.sf.clamp(5, 12);
        let bw_code = bw_to_sx1262(cfg.bw_hz);
        let cr_code = (cfg.cr.clamp(5, 8) - 4) as u8; // 1=4/5, 2=4/6, 3=4/7, 4=4/8
        let ldro = if (sf >= 11 && cfg.bw_hz <= 125_000) || (sf >= 12 && cfg.bw_hz <= 250_000) {
            1
        } else {
            0
        };
        self.write_cmd(OP_SET_MODULATION_PARAMS, &[sf, bw_code, cr_code, ldro])?;

        // Default RX packet params (explicit header, max 255 bytes, CRC ON, standard IQ)
        self.set_packet_params(255)?;

        // LoRa sync word: 0x12 (MeshCore private) -> 0x1424; 0x34 (public) -> 0x3444
        let sw_msb = (cfg.sync_word & 0xF0) | 0x04;
        let sw_lsb = ((cfg.sync_word & 0x0F) << 4) | 0x04;
        self.write_reg(REG_LORA_SYNC_WORD_MSB, &[sw_msb, sw_lsb])?;
        Ok(())
    }

    fn set_packet_params(&mut self, payload_len: u8) -> Result<(), RadioError> {
        let p = self.cfg.preamble_len.to_be_bytes();
        // preamble MSB, preamble LSB, headerType=0 (explicit), payloadLen, crcType=1 (ON), invertIQ=0
        self.write_cmd(OP_SET_PACKET_PARAMS, &[p[0], p[1], 0x00, payload_len, 0x01, 0x00])
    }

    /// Enters continuous RX mode (`timeout = 0xFFFFFF`) with SX1262 boosted RX gain (+3 dB).
    pub fn start_rx(&mut self) -> Result<(), RadioError> {
        self.set_packet_params(255)?;
        self.write_reg(0x08AC, &[0x96])?;
        self.clear_irq(IRQ_ALL)?;
        self.write_cmd(OP_SET_RX, &[0xFF, 0xFF, 0xFF])
    }

    /// Duty-cycle RX: `rxPeriod` / `sleepPeriod` in RTC steps of 15.625 µs.
    pub fn start_rx_duty_cycle(&mut self, rx_ms: u32, sleep_ms: u32) -> Result<(), RadioError> {
        self.set_packet_params(255)?;
        self.write_reg(0x08AC, &[0x96])?;
        self.clear_irq(IRQ_ALL)?;
        let rx_ticks = ms_to_rtc_ticks(rx_ms);
        let sleep_ticks = ms_to_rtc_ticks(sleep_ms);
        let mut args = [0u8; 6];
        args[0..3].copy_from_slice(&rx_ticks.to_be_bytes()[1..4]);
        args[3..6].copy_from_slice(&sleep_ticks.to_be_bytes()[1..4]);
        self.write_cmd(OP_SET_RX_DUTY_CYCLE, &args)
    }

    /// Applies [`ListenMode`] and arms the modem accordingly.
    pub fn apply_listen_mode(&mut self, mode: ListenMode) -> Result<(), RadioError> {
        // Duty-cycle sleep can hold BUSY for the whole sleep window (~500 ms).
        self.wait_busy(600)?;
        self.write_cmd(OP_SET_STANDBY, &[0x00])?;
        self.listen_mode = mode;
        self.rearm_rx()
    }

    /// Re-arms RX using the last applied listen mode.
    pub fn rearm_rx(&mut self) -> Result<(), RadioError> {
        match self.listen_mode {
            ListenMode::Continuous => self.start_rx(),
            ListenMode::Duty { rx_ms, sleep_ms } => self.start_rx_duty_cycle(rx_ms, sleep_ms),
        }
    }

    /// Current listen mode latched on the modem.
    pub fn listen_mode(&self) -> ListenMode {
        self.listen_mode
    }

    /// Non-blocking poll for a received packet. While `DIO1` is LOW it only
    /// takes a rate-limited idle RSSI sample (noise floor) and returns `Ok(None)`.
    pub fn poll_rx(&mut self, out: &mut [u8]) -> Result<Option<RxMeta>, RadioError> {
        if let Some((buf, meta)) = self.stash.take() {
            let n = buf.len().min(out.len());
            out[..n].copy_from_slice(&buf[..n]);
            return Ok(Some(RxMeta { len: n, ..meta }));
        }
        if self.dio1.is_low() {
            self.sample_floor();
            return Ok(None);
        }
        self.service_irq(out)
    }

    /// Reads one idle RSSI sample when due. Only in continuous RX: in duty-cycle
    /// mode the chip may be asleep and a command would break its cadence.
    fn sample_floor(&mut self) {
        if self.floor_every_ms == 0 || !matches!(self.listen_mode, ListenMode::Continuous) {
            return;
        }
        let period = Duration::from_millis(u64::from(self.floor_every_ms));
        if self.last_floor_at.is_some_and(|t| t.elapsed() < period) {
            return;
        }
        self.last_floor_at = Some(Instant::now());
        match self.get_rssi_inst() {
            Ok(dbm) => {
                self.floor_err_streak = 0;
                if is_valid_sample(dbm) {
                    self.noise.update(dbm);
                    self.floor_sample = Some(dbm);
                }
            }
            Err(_) => self.floor_err_streak = self.floor_err_streak.saturating_add(1),
        }
    }

    /// Sets the idle floor-sample period (`0` disables sampling).
    pub fn set_floor_sample_ms(&mut self, ms: u32) {
        self.floor_every_ms = ms;
    }

    /// Takes the newest idle RSSI sample, if one arrived since the last call.
    pub fn take_floor_sample(&mut self) -> Option<i16> {
        self.floor_sample.take()
    }

    /// Consecutive failed idle RSSI reads (a stuck BUSY line or SPI fault).
    pub fn floor_err_streak(&self) -> u8 {
        self.floor_err_streak
    }

    /// `(defers, waited_ms)` from the last [`Self::transmit`] listen-before-talk.
    pub fn last_lbt(&self) -> (u16, u32) {
        self.last_lbt
    }

    /// Moves a packet that completed while TX was pending into the stash so
    /// the TX buffer write (shared RX/TX buffer) cannot clobber it.
    fn stash_rx(&mut self) {
        if self.stash.is_some() || self.dio1.is_low() {
            return;
        }
        let mut buf = alloc::vec![0u8; 255];
        if let Ok(Some(meta)) = self.service_irq(&mut buf) {
            buf.truncate(meta.len);
            self.stash = Some((buf, meta));
        }
    }

    /// Holds TX while the channel reads busy (RSSI above the tracked floor),
    /// with a random 20–120 ms backoff, for at most [`LBT_MAX_WAIT_MS`].
    fn listen_before_talk(&mut self) {
        self.last_lbt = (0, 0);
        if !matches!(self.listen_mode, ListenMode::Continuous) || self.noise.floor_dbm().is_none() {
            return;
        }
        let (mut defers, mut waited) = (0u16, 0u32);
        while waited < LBT_MAX_WAIT_MS {
            self.stash_rx();
            let Ok(rssi) = self.get_rssi_inst() else { break };
            if !self.noise.is_busy(rssi, LBT_MARGIN_DB) {
                break;
            }
            // xorshift32 seeded with the tick counter: decorrelates nodes that
            // heard the same packet end.
            let mut x = self.lbt_rng ^ (Instant::now().as_ticks() as u32) ^ 1;
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            self.lbt_rng = x;
            let backoff = 20 + x % 101;
            self.delay.delay_millis(backoff);
            waited += backoff;
            defers = defers.saturating_add(1);
        }
        self.last_lbt = (defers, waited);
    }

    /// Handles a raised DIO1: RX_DONE reads the packet, timeouts/CRC errors re-arm.
    fn service_irq(&mut self, out: &mut [u8]) -> Result<Option<RxMeta>, RadioError> {
        let irq = self.get_irq()?;
        self.clear_irq(irq)?;

        // Duty-cycle RX raises TIMEOUT at the end of each RX window; the chip
        // continues the sleep→RX cadence on its own — do not force SetRx.
        if (irq & IRQ_TIMEOUT) != 0 && (irq & IRQ_RX_DONE) == 0 {
            if matches!(self.listen_mode, ListenMode::Continuous) {
                let _ = self.rearm_rx();
            }
            return Ok(None);
        }

        if (irq & IRQ_CRC_ERR) != 0 {
            let _ = self.rearm_rx();
            return Err(RadioError::CrcError);
        }
        if (irq & IRQ_RX_DONE) == 0 {
            return Ok(None);
        }

        let mut status = [0u8; 2];
        self.read_cmd(OP_GET_RX_BUFFER_STATUS, &mut status)?;
        let rx_len = usize::from(status[0]).min(out.len());
        let rx_offset = status[1];

        if rx_len > 0 {
            self.read_buffer(rx_offset, &mut out[..rx_len])?;
        }

        let mut pkt_status = [0u8; 3];
        self.read_cmd(OP_GET_PACKET_STATUS, &mut pkt_status)?;
        let rssi_dbm = -(i16::from(pkt_status[0]) / 2);
        // SNR is signed 8-bit in quarter-dB -> tenths of a dB: (raw * 10) / 4
        let snr_x10 = (i16::from(pkt_status[1] as i8) * 10) / 4;

        // RX_DONE leaves the chip in STBY_RC — always re-arm listen mode.
        let _ = self.rearm_rx();
        Ok(Some(RxMeta {
            len: rx_len,
            rssi_dbm,
            snr_x10,
        }))
    }

    /// Transmits `data` (up to 255 bytes), waits for `TxDone`, then re-arms listen mode.
    pub fn transmit(&mut self, data: &[u8]) -> Result<(), RadioError> {
        self.last_lbt = (0, 0);
        if data.is_empty() || data.len() > 255 {
            return Err(RadioError::PayloadTooLong);
        }
        let _busy = power::BusyGuard::acquire();
        self.listen_before_talk();
        self.stash_rx();
        self.write_cmd(OP_SET_STANDBY, &[0x00])?;
        self.set_packet_params(data.len() as u8)?;
        self.write_buffer(0x00, data)?;
        self.clear_irq(IRQ_ALL)?;
        // TX with 4 s hardware timeout (4_000_000 / 15.625 = 256_000 = 0x03E800)
        self.write_cmd(OP_SET_TX, &[0x03, 0xE8, 0x00])?;

        // Wait for DIO1 (TxDone or Timeout) up to ~4.2 s
        let mut waited_ms = 0u32;
        while self.dio1.is_low() {
            if waited_ms >= 4200 {
                self.last_tx_at = Some(Instant::now());
                power::note_tx_done();
                let _ = self.apply_listen_mode(power::desired_listen_mode());
                return Err(RadioError::TxTimeout);
            }
            self.delay.delay_millis(2);
            waited_ms += 2;
        }

        self.last_tx_at = Some(Instant::now());
        let irq = self.get_irq()?;
        self.clear_irq(IRQ_ALL)?;
        power::note_tx_done();
        let _ = self.apply_listen_mode(power::desired_listen_mode());

        if (irq & IRQ_TX_DONE) != 0 {
            Ok(())
        } else {
            Err(RadioError::TxTimeout)
        }
    }

    /// Returns `true` when at least `cooldown` has elapsed since the last LoRa TX finished.
    /// Used to avoid sampling the battery ADC while the cell is still recovering from TX sag.
    pub fn tx_settled(&self, cooldown: Duration) -> bool {
        self.last_tx_at.map_or(true, |t| t.elapsed() >= cooldown)
    }

    /// Prepares the modem for a spectrum sweep: narrow 62.5 kHz receive
    /// bandwidth (the resolution filter) with the mesh SF/CR kept. The mesh
    /// configuration is restored afterwards via [`Self::apply_config`].
    pub fn spectrum_prepare(&mut self) -> Result<(), RadioError> {
        self.write_cmd(OP_SET_STANDBY, &[0x00])?;
        let sf = self.cfg.sf.clamp(5, 12);
        let cr_code = (self.cfg.cr.clamp(5, 8) - 4) as u8;
        self.write_cmd(OP_SET_MODULATION_PARAMS, &[sf, bw_to_sx1262(62_500), cr_code, 0])
    }

    /// Measures one sweep bin: retune, enter RX, settle, then peak-hold a few
    /// instantaneous-RSSI reads. Returns `-200` when every read looked like a
    /// bus glitch (real channel power at this bandwidth never nears -5 dBm),
    /// so callers keep the bin's previous value.
    pub fn spectrum_measure(&mut self, freq_hz: u32) -> Result<i16, RadioError> {
        self.write_cmd(OP_SET_STANDBY, &[0x00])?;
        let rf_freq = (((freq_hz as u64) << 25) / 32_000_000) as u32;
        self.write_cmd(OP_SET_RF_FREQUENCY, &rf_freq.to_be_bytes())?;
        self.start_rx()?;
        // Instantaneous RSSI needs a couple of ms in RX to settle after a
        // retune; early reads report the reset default and lose the max().
        self.delay.delay_millis(2);
        let mut peak = -200i16;
        for _ in 0..3 {
            let r = self.get_rssi_inst()?;
            if (-180..=-5).contains(&r) && r > peak {
                peak = r;
            }
            self.delay.delay_millis(1);
        }
        Ok(peak)
    }

    /// Reads instantaneous RSSI in dBm while in RX mode (useful for noise floor / spectrum).
    pub fn get_rssi_inst(&mut self) -> Result<i16, RadioError> {
        let mut raw = [0u8; 1];
        self.read_cmd(OP_GET_RSSI_INST, &mut raw)?;
        Ok(-(i16::from(raw[0]) / 2))
    }

    pub fn config(&self) -> RadioConfig {
        self.cfg
    }

    fn get_irq(&mut self) -> Result<u16, RadioError> {
        let mut buf = [0u8; 2];
        self.read_cmd(OP_GET_IRQ_STATUS, &mut buf)?;
        Ok(u16::from_be_bytes(buf))
    }

    fn clear_irq(&mut self, mask: u16) -> Result<(), RadioError> {
        self.write_cmd(OP_CLEAR_IRQ_STATUS, &mask.to_be_bytes())
    }

    fn wait_busy(&self, timeout_ms: u32) -> Result<(), RadioError> {
        let mut elapsed_us = 0u32;
        let limit_us = timeout_ms.saturating_mul(1000);
        while self.busy.is_high() {
            if elapsed_us >= limit_us {
                return Err(RadioError::BusyTimeout);
            }
            self.delay.delay_micros(50);
            elapsed_us += 50;
        }
        Ok(())
    }

    fn with_bus<T, F>(&mut self, f: F) -> Result<T, RadioError>
    where
        F: FnOnce(&mut esp_hal::spi::master::SpiDma<'a, esp_hal::Blocking>) -> Result<T, RadioError>,
    {
        // Duty-cycle RX sleeps with BUSY high; allow up to one Saver sleep window.
        self.wait_busy(600)?;
        let mut spi = self.spi.try_borrow_mut().map_err(|_| RadioError::BusBusy)?;
        spi.apply_config(&SpiConfig::default().with_frequency(Rate::from_hz(RADIO_HZ)))
            .map_err(|_| RadioError::Spi)?;
        self.cs.set_low();
        let res = f(&mut spi);
        self.cs.set_high();
        let _ = spi.apply_config(&SpiConfig::default().with_frequency(Rate::from_hz(LCD_HZ)));
        res
    }

    fn write_cmd(&mut self, opcode: u8, params: &[u8]) -> Result<(), RadioError> {
        self.with_bus(|spi| {
            spi.write(&[opcode]).map_err(|_| RadioError::Spi)?;
            if !params.is_empty() {
                spi.write(params).map_err(|_| RadioError::Spi)?;
            }
            Ok(())
        })
    }

    fn read_cmd(&mut self, opcode: u8, out: &mut [u8]) -> Result<(), RadioError> {
        self.with_bus(|spi| {
            spi.write(&[opcode, 0x00]).map_err(|_| RadioError::Spi)?;
            spi.read(out).map_err(|_| RadioError::Spi)?;
            Ok(())
        })
    }

    fn write_reg(&mut self, addr: u16, data: &[u8]) -> Result<(), RadioError> {
        let a = addr.to_be_bytes();
        self.with_bus(|spi| {
            spi.write(&[OP_WRITE_REGISTER, a[0], a[1]])
                .map_err(|_| RadioError::Spi)?;
            spi.write(data).map_err(|_| RadioError::Spi)?;
            Ok(())
        })
    }

    fn read_reg(&mut self, addr: u16, out: &mut [u8]) -> Result<(), RadioError> {
        let a = addr.to_be_bytes();
        self.with_bus(|spi| {
            spi.write(&[OP_READ_REGISTER, a[0], a[1], 0x00])
                .map_err(|_| RadioError::Spi)?;
            spi.read(out).map_err(|_| RadioError::Spi)?;
            Ok(())
        })
    }

    fn write_buffer(&mut self, offset: u8, data: &[u8]) -> Result<(), RadioError> {
        self.with_bus(|spi| {
            spi.write(&[OP_WRITE_BUFFER, offset])
                .map_err(|_| RadioError::Spi)?;
            spi.write(data).map_err(|_| RadioError::Spi)?;
            Ok(())
        })
    }

    fn read_buffer(&mut self, offset: u8, out: &mut [u8]) -> Result<(), RadioError> {
        self.with_bus(|spi| {
            spi.write(&[OP_READ_BUFFER, offset, 0x00])
                .map_err(|_| RadioError::Spi)?;
            spi.read(out).map_err(|_| RadioError::Spi)?;
            Ok(())
        })
    }
}

/// Session LoRa airtime accounting for the Airtime app.
///
/// Fed from every radio TX/RX site (main-loop packet paths, Discover,
/// Admin/Terminal via `admin::Link`): cumulative TX/RX airtime estimated
/// with `RadioConfig::estimate_airtime_ms`, packet/error counters, and a
/// rolling 60-second utilization history — one sample per second holding
/// the % of that second this radio spent on air (TX + received packets).
/// Session-scoped (resets at boot); nothing is persisted.
pub struct AirtimeTracker {
    tx_ms: u64,
    rx_ms: u64,
    tx_pkts: u32,
    rx_pkts: u32,
    err_pkts: u32,
    bucket_ms: u32,
    samples: alloc::vec::Vec<f32>,
    /// Listen-before-talk holds. Kept apart from `tx_ms`/`bucket_ms`: waiting
    /// in RX radiates nothing and must not count as airtime.
    lbt_defers: u32,
    lbt_wait_ms: u64,
}

impl AirtimeTracker {
    pub const fn new() -> Self {
        Self {
            tx_ms: 0,
            rx_ms: 0,
            tx_pkts: 0,
            rx_pkts: 0,
            err_pkts: 0,
            bucket_ms: 0,
            samples: alloc::vec::Vec::new(),
            lbt_defers: 0,
            lbt_wait_ms: 0,
        }
    }

    /// Records the listen-before-talk backoffs taken before one transmission.
    pub fn note_lbt_wait(&mut self, defers: u16, wait_ms: u32) {
        self.lbt_defers = self.lbt_defers.saturating_add(u32::from(defers));
        self.lbt_wait_ms = self.lbt_wait_ms.saturating_add(u64::from(wait_ms));
    }

    pub fn lbt_defers(&self) -> u32 {
        self.lbt_defers
    }

    pub fn lbt_wait_ms(&self) -> u64 {
        self.lbt_wait_ms
    }

    pub fn note_tx(&mut self, airtime_ms: u32) {
        self.tx_ms += u64::from(airtime_ms);
        self.tx_pkts = self.tx_pkts.saturating_add(1);
        self.bucket_ms = self.bucket_ms.saturating_add(airtime_ms);
    }

    pub fn note_rx(&mut self, airtime_ms: u32) {
        self.rx_ms += u64::from(airtime_ms);
        self.rx_pkts = self.rx_pkts.saturating_add(1);
        self.bucket_ms = self.bucket_ms.saturating_add(airtime_ms);
    }

    /// TX failure, RX CRC error, or undecodable packet.
    pub fn note_err(&mut self) {
        self.err_pkts = self.err_pkts.saturating_add(1);
    }

    /// Closes the current 1-second bucket and pushes its utilization %.
    pub fn roll_second(&mut self) {
        let pct = (self.bucket_ms as f32 / 10.0).clamp(0.0, 100.0);
        self.bucket_ms = 0;
        self.samples.push(pct);
        if self.samples.len() > 60 {
            self.samples.remove(0);
        }
    }

    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    pub fn avg_pct(&self) -> f32 {
        if self.samples.is_empty() {
            0.0
        } else {
            self.samples.iter().sum::<f32>() / self.samples.len() as f32
        }
    }

    pub fn peak_pct(&self) -> f32 {
        self.samples.iter().copied().fold(0.0_f32, f32::max)
    }

    pub fn tx_secs(&self) -> f32 {
        self.tx_ms as f32 / 1000.0
    }

    pub fn rx_secs(&self) -> f32 {
        self.rx_ms as f32 / 1000.0
    }

    pub fn tx_pkts(&self) -> u32 {
        self.tx_pkts
    }

    pub fn rx_pkts(&self) -> u32 {
        self.rx_pkts
    }

    pub fn err_pkts(&self) -> u32 {
        self.err_pkts
    }
}

fn bw_to_sx1262(bw_hz: u32) -> u8 {
    match bw_hz {
        0..=9_000 => 0x00,        // 7.8 kHz
        9_001..=13_000 => 0x08,   // 10.4 kHz
        13_001..=18_000 => 0x01,  // 15.6 kHz
        18_001..=25_000 => 0x09,  // 20.8 kHz
        25_001..=36_000 => 0x02,  // 31.25 kHz
        36_001..=50_000 => 0x0A,  // 41.7 kHz
        50_001..=90_000 => 0x03,  // 62.5 kHz
        90_001..=180_000 => 0x04, // 125 kHz
        180_001..=350_000 => 0x05,// 250 kHz
        _ => 0x06,                // 500 kHz
    }
}

/// Converts milliseconds to SX1262 RTC steps (15.625 µs). Caps at 24-bit.
fn ms_to_rtc_ticks(ms: u32) -> u32 {
    // ticks = ms * 1000 / 15.625 = ms * 64
    ms.saturating_mul(64).min(0x00FF_FFFF)
}

/// Flood vs direct mesh route (drives TX counter bumps).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxRoute {
    Flood,
    Direct,
}

/// Shared LoRa TX tail: encode, transmit, dedup, airtime, route counters.
#[inline(never)]
pub fn tx_packet<'r, 'd, const N: usize>(
    radio: &mut Option<Sx1262Radio<'r, 'd>>,
    dedup: &mut DedupCache<N>,
    airtime: &mut AirtimeTracker,
    tx_flood_total: &mut i32,
    tx_direct_total: Option<&mut i32>,
    route: TxRoute,
    pkt: &Packet,
) -> Result<usize, &'static str> {
    let r = radio.as_mut().ok_or("Radio offline")?;
    let wire = pkt.encode().map_err(|_| "Packet too long")?;
    let sent = r.transmit(&wire);
    let (defers, waited_ms) = r.last_lbt();
    airtime.note_lbt_wait(defers, waited_ms);
    sent.map_err(|e| {
        airtime.note_err();
        println!("Metis Mesh OS: LoRa TX failed ({e:?})");
        "LoRa TX failed"
    })?;
    let air_ms = r.config().estimate_airtime_ms(wire.len());
    airtime.note_tx(air_ms);
    dedup.check_and_insert(pkt.dedup_hash());
    match route {
        TxRoute::Flood => *tx_flood_total += 1,
        TxRoute::Direct => {
            if let Some(d) = tx_direct_total {
                *d += 1;
            }
        }
    }
    Ok(wire.len())
}

// ---- Spectrum analyzer pumps (extracted from main.rs) ----

/// Main-loop spectrum analyzer locals (`.mapp` host + radio borrow).
pub struct SpectrumEngine {
    pub state: metis_mesh_core::spectrum::SpectrumState,
    pub open: bool,
    pub scanning: bool,
    pub width: u8,
    pub view: u8,
    pub center_hz: u32,
    pub pos: usize,
    pub err_logged: bool,
}

impl SpectrumEngine {
    pub fn new(cfg_hz: u32) -> Self {
        Self {
            state: metis_mesh_core::spectrum::SpectrumState::new(),
            open: false,
            scanning: false,
            width: metis_mesh_core::spectrum::WIDTH_FULL,
            view: metis_mesh_core::spectrum::VIEW_CHANNEL,
            center_hz: cfg_hz,
            pos: 0,
            err_logged: false,
        }
    }

    /// Per-frame step; returns `true` while the sweep owns the radio.
    pub fn step(
        &mut self,
        running: bool,
        cfg: RadioConfig,
        radio: &mut Option<Sx1262Radio<'_, '_>>,
    ) -> bool {
        spectrum_step(
            &mut self.state,
            &mut self.open,
            &mut self.scanning,
            self.width,
            self.view,
            &mut self.center_hz,
            &mut self.pos,
            &mut self.err_logged,
            running,
            cfg,
            radio,
        )
    }

    pub fn drain_intents(
        &mut self,
        host: &crate::apps::HostTelemetry,
        cfg: RadioConfig,
        radio: &mut Option<Sx1262Radio<'_, '_>>,
    ) {
        spectrum_drain_intents(
            host,
            &mut self.state,
            self.open,
            &mut self.scanning,
            &mut self.width,
            &mut self.view,
            &mut self.center_hz,
            &mut self.pos,
            &mut self.err_logged,
            cfg,
            radio,
        );
    }
}

/// Per-frame spectrum engine step: handles app open/close edges (borrow /
/// restore the radio) and sweeps a few bins. Returns `true` while the sweep
/// owns the radio (mesh RX/TX must yield). Kept `#[inline(never)]` so its
/// literals stay out of the main task's literal pool.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn spectrum_step(
    state: &mut metis_mesh_core::spectrum::SpectrumState,
    open: &mut bool,
    scanning: &mut bool,
    width: u8,
    view: u8,
    center_hz: &mut u32,
    pos: &mut usize,
    err_logged: &mut bool,
    running: bool,
    cfg: RadioConfig,
    radio: &mut Option<Sx1262Radio>,
) -> bool {
    use metis_mesh_core::spectrum::{span_range, SPEC_BINS};
    if running && !*open {
        *open = true;
        *center_hz = cfg.freq_hz;
        let (lo, hi) = span_range(width, view, *center_hz);
        state.set_span(lo, hi);
        *pos = 0;
        *err_logged = false;
        if let Some(r) = radio.as_mut() {
            match r.spectrum_prepare() {
                Ok(()) => *scanning = true,
                Err(e) => println!("Metis Mesh OS: spectrum prepare failed ({e:?})"),
            }
        }
    } else if !running && *open {
        *open = false;
        if *scanning {
            *scanning = false;
            spectrum_restore(radio, cfg);
        }
    }
    if *open && *scanning {
        if let Some(r) = radio.as_mut() {
            // A few bins per frame (~3 ms each) keeps the UI responsive.
            for _ in 0..6 {
                let f = state.bin_freq_hz(*pos);
                match r.spectrum_measure(f) {
                    Ok(v) if v > -200 => state.record_bin(*pos, v),
                    Ok(_) => {}
                    Err(e) => {
                        if !*err_logged {
                            *err_logged = true;
                            println!("Metis Mesh OS: spectrum measure failed ({e:?})");
                        }
                    }
                }
                *pos += 1;
                if *pos >= SPEC_BINS {
                    *pos = 0;
                    state.complete_sweep();
                }
            }
        }
    }
    *open && *scanning
}

/// Hands the radio back to the mesh after a spectrum scan.
#[inline(never)]
pub fn spectrum_restore(radio: &mut Option<Sx1262Radio>, cfg: RadioConfig) {
    if let Some(r) = radio.as_mut() {
        let restored = match r.apply_config(cfg) {
            Ok(()) => r.apply_listen_mode(power::desired_listen_mode()),
            Err(e) => Err(e),
        };
        if let Err(e) = restored {
            println!("Metis Mesh OS: spectrum restore failed ({e:?})");
        }
    }
}

/// Applies Start/Stop + span intents raised by the Spectrum `.mapp`.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn spectrum_drain_intents(
    host: &crate::apps::HostTelemetry,
    state: &mut metis_mesh_core::spectrum::SpectrumState,
    open: bool,
    scanning: &mut bool,
    width: &mut u8,
    view: &mut u8,
    center_hz: &mut u32,
    pos: &mut usize,
    err_logged: &mut bool,
    cfg: RadioConfig,
    radio: &mut Option<Sx1262Radio>,
) {
    use metis_mesh_core::spectrum::span_range;
    // Re-aims the sweep at the current width/view around the active channel.
    fn retarget(
        state: &mut metis_mesh_core::spectrum::SpectrumState,
        width: u8,
        view: u8,
        center_hz: &mut u32,
        pos: &mut usize,
        cfg: RadioConfig,
    ) {
        *center_hz = cfg.freq_hz;
        let (lo, hi) = span_range(width, view, *center_hz);
        state.set_span(lo, hi);
        *pos = 0;
    }
    if host.spec_scan_toggle {
        if *scanning {
            *scanning = false;
            spectrum_restore(radio, cfg);
        } else if open {
            retarget(state, *width, *view, center_hz, pos, cfg);
            *err_logged = false;
            if let Some(r) = radio.as_mut() {
                match r.spectrum_prepare() {
                    Ok(()) => *scanning = true,
                    Err(e) => println!("Metis Mesh OS: spectrum prepare failed ({e:?})"),
                }
            }
        }
    }
    if let Some(w) = host.spec_set_width {
        let w = w.clamp(0, 3) as u8;
        if open && w != *width {
            *width = w;
            retarget(state, w, *view, center_hz, pos, cfg);
        } else {
            *width = w;
        }
    }
    if let Some(v) = host.spec_set_view {
        let v = v.clamp(0, 1) as u8;
        if open && v != *view {
            *view = v;
            retarget(state, *width, v, center_hz, pos, cfg);
        } else {
            *view = v;
        }
    }
}

/// Formats a Hz frequency as MHz with up to 3 decimals, trailing zeros
/// trimmed (`902`, `910.525`, `914.938`) for spectrum axis labels.
pub fn fmt_mhz(hz: u32) -> alloc::string::String {
    use alloc::format;
    use alloc::string::String;
    let raw = format!("{:.3}", hz as f64 / 1_000_000.0);
    let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
    String::from(trimmed)
}
