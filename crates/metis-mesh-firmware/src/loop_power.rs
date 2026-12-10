//! Battery / power-related render-loop helpers (carved from `async fn main`).

use alloc::format;
use alloc::vec::Vec;

use embassy_time::{Duration, Instant};
use esp_hal::analog::adc::{Adc, AdcCalCurve, AdcPin};
use esp_hal::peripherals::{ADC1, GPIO4};
use esp_println::println;
use metis_mesh_core::battery::{ChargeDetector, DischargeRatchet};
use metis_mesh_core::identity::NodeIdentity;
use metis_mesh_core::meshcore::{ChannelSecret, RadioConfig};
use metis_mesh_ui::MetisMeshWindow;
use slint::SharedString;

use crate::board::BatteryMonitor;
use crate::ExtraChannel;

/// ADC1 driver used for the GPIO4 battery divider.
pub type BatteryAdc = Adc<'static, ADC1<'static>, esp_hal::Blocking>;
/// eFuse-curve-calibrated GPIO4 battery sense pin.
pub type BatteryPin = AdcPin<GPIO4<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>;

/// Publishes live cell voltage for Market Node Diagnostics / companion telemetry.
pub fn publish_resting_mv(ui: &MetisMeshWindow, raw_mv: u32) {
    ui.set_battery_resting_mv(raw_mv as i32);
}

pub fn read_battery_adc_mv(adc: &mut BatteryAdc, pin: &mut BatteryPin) -> Option<u32> {
    // 8-sample trimmed mean (drop min and max) to reject SPI/LoRa switching spikes.
    let mut sum: u32 = 0;
    let mut min_v: u32 = u32::MAX;
    let mut max_v: u32 = 0;
    let mut count: u32 = 0;
    for _ in 0..8 {
        if let Ok(mv) = nb::block!(adc.read_oneshot(pin)) {
            let v = u32::from(mv);
            sum += v;
            if v < min_v { min_v = v; }
            if v > max_v { max_v = v; }
            count += 1;
        }
    }
    if count >= 3 {
        Some((sum - min_v - max_v) / (count - 2))
    } else if count > 0 {
        Some(sum / count)
    } else {
        None
    }
}

/// Polls the GPIO4 battery ADC every 5 seconds (8-sample trimmed mean, eFuse-calibrated mV),
/// skipping reads while `tx_settled` is false so +22 dBm LoRa current sag doesn't bias the
/// reading. Updates the status bar, resting mV telemetry, and companion snapshot.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn poll_battery(
    ui: &MetisMeshWindow,
    tx_settled: bool,
    adc: &mut BatteryAdc,
    pin: &mut BatteryPin,
    battery: &mut BatteryMonitor,
    charge_detector: &mut ChargeDetector,
    discharge_ratchet: &mut DischargeRatchet,
    last_bat_poll: &mut Instant,
    charge_anchor: &mut Option<(u8, Instant)>,
    last_charge_edge: &mut Instant,
    extra_channels: &[ExtraChannel],
    public_secret: &ChannelSecret,
    identity: &NodeIdentity,
    active_radio_cfg: &RadioConfig,
) {
    if last_bat_poll.elapsed() < Duration::from_secs(5) || !tx_settled {
        return;
    }
    *last_bat_poll = Instant::now();
    let Some(adc_mv) = read_battery_adc_mv(adc, pin) else {
        return;
    };
    // `0` = built-in LiPo curve (user "calibrate as full" UI removed).
    const FULL_MV: u32 = 0;
    let prev_charging = ui.get_battery_charging();
    let prev_shown_pct = ui.get_battery_raw_pct().clamp(0, 100) as u8;
    let (mut bat_mv, mut raw_pct) = battery.update(adc_mv, FULL_MV);
    // Detector uses the raw reading: the EMA would blunt the fast plug/unplug step.
    let charging = charge_detector.update(adc_mv.saturating_mul(2));

    if prev_charging && !charging {
        // USB unplugged: snap the EMA directly to the real resting cell voltage so
        // the level shows straight away instead of ticking down over ~80 s.
        let (snapped_mv, snapped_pct) = battery.snap(adc_mv, FULL_MV);
        bat_mv = snapped_mv;
        raw_pct = snapped_pct;
        *charge_anchor = None;
        discharge_ratchet.reset();
        println!(
            "Metis Mesh OS: USB unplugged, resting {}.{:02} V ({}%)",
            bat_mv / 1000,
            (bat_mv % 1000) / 10,
            raw_pct
        );
    } else if !prev_charging && charging {
        // USB plugged in: anchor to the true resting % so TP4065B IR-drop boost
        // doesn't falsely shoot the percentage straight to 100% in 30 seconds.
        // The percentage is not shown on screen while charging (bolt only).
        *charge_anchor = Some((prev_shown_pct, Instant::now()));
        discharge_ratchet.reset();
    }
    if charging != prev_charging {
        *last_charge_edge = Instant::now();
    }

    let shown_pct = match (charging, *charge_anchor) {
        (true, Some((base_pct, started_at))) => {
            let max_pct = base_pct
                .saturating_add((started_at.elapsed().as_secs() / 60).min(100) as u8)
                .min(100);
            discharge_ratchet.update(raw_pct.min(max_pct), true)
        }
        _ => discharge_ratchet.update(raw_pct, charging),
    };

    if charging != prev_charging {
        println!(
            "Metis Mesh OS: battery trend -> {} ({}.{:02} V, {}%)",
            if charging { "charging" } else { "not charging" },
            bat_mv / 1000,
            (bat_mv % 1000) / 10,
            shown_pct
        );
    }
    ui.set_battery_charging(charging);
    ui.set_battery_raw_pct(shown_pct as i32);
    ui.set_battery_v(SharedString::from(format!(
        "{}.{:02} V",
        bat_mv / 1000,
        (bat_mv % 1000) / 10
    )));
    publish_resting_mv(ui, bat_mv);
    let rows: Vec<(&str, [u8; 16])> = extra_channels
        .iter()
        .map(|c| (c.name.as_str(), c.secret.0))
        .collect();
    crate::wireless::send_companion_snapshot(
        ui.get_node_name().as_str(),
        identity,
        active_radio_cfg,
        bat_mv,
        crate::wireless::companion_channels(public_secret, &rows),
        Vec::new(),
        0,
        ui.get_path_hash_bytes().clamp(1, 3) as u8,
    );
}
