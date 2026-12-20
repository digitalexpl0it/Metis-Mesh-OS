//! T-Deck Plus GNSS receiver driver (`UART1`, `GPIO43` TX / `GPIO44` RX).
//!
//! Auto-detects the factory baud rate: starts at `38400` (u-blox MIA-M10Q on T-Deck Plus)
//! and falls back to `9600` (Quectel L76K) if no checksum-valid NMEA sentence arrives within
//! 3 seconds. Once locked, publishes every [`GpsFix`] (including UTC time) via [`GPS_FIX`].
//!
//! [`GPS_POWER_CMD`] selects Off / Balanced / High Accuracy. Off sends a u-blox
//! `UBX-RXM-PMREQ` (backup+force) when possible and stops reading until woken; Balanced and
//! High Accuracy both track continuously (High publishes every fix; Balanced throttles UI
//! publishes to ~2 s).

use embassy_futures::select::{select3, Either3};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::{
    uart::{Config as UartConfig, Uart},
    Async,
};
use metis_mesh_core::gps::{GpsFix, GpsSkyplot, NmeaParser};

/// Latest decoded GNSS fix published by [`gps_task`].
pub static GPS_FIX: Signal<CriticalSectionRawMutex, GpsFix> = Signal::new();

/// Latest decoded GNSS satellite skyplot (`$xxGSV` + `$xxGSA`) published by [`gps_task`].
pub static GPS_SKYPLOT: Signal<CriticalSectionRawMutex, GpsSkyplot> = Signal::new();

/// Power-mode commands from Settings (`0` Off, `1` Balanced, `2` High Accuracy).
pub static GPS_POWER_CMD: Signal<CriticalSectionRawMutex, u8> = Signal::new();

const BAUD_CANDIDATES: [u32; 2] = [38_400, 9_600];

/// UBX-RXM-PMREQ (class 0x02, id 0x41) v0: duration=0, flags=backup — software standby.
/// Checksum is precomputed for this fixed payload.
const UBX_PMREQ_BACKUP: &[u8] = &[
    0xB5, 0x62, 0x02, 0x41, 0x08, 0x00, // hdr
    0x00, 0x00, 0x00, 0x00, // duration
    0x02, 0x00, 0x00, 0x00, // flags: backup
    0x4D, 0x3B, // CK_A CK_B
];

#[embassy_executor::task]
pub async fn gps_task(mut uart: Uart<'static, Async>) {
    let mut parser = NmeaParser::new();
    let mut buf = [0u8; 64];
    let mut baud_idx: usize = 0;
    let mut locked_baud = false;
    let mut logged_utc = false;
    let mut last_has_fix = false;
    let mut probe_started = Instant::now();
    let mut mode: u8 = 1; // Balanced until Settings applies
    // Epoch so the first Balanced fix publishes immediately. Do NOT use
    // `Instant::now() - 10s` — embassy panics if uptime is still under 10s when
    // this task first runs (common: spawned early, first polled after boot yield).
    let mut last_publish = Instant::from_ticks(0);
    // Separate from `last_publish`: sharing it starved the skyplot, because the fix
    // publish just before always reset the 2 s throttle.
    let mut last_sky_publish = Instant::from_ticks(0);

    loop {
        if mode == 0 {
            // Soft-standby: ask MIA-M10Q to backup; L76K ignores UBX harmlessly.
            let _ = uart.write_async(UBX_PMREQ_BACKUP).await;
            let _ = uart.flush_async().await;
            esp_println::println!("Metis Mesh OS: GNSS power mode Off (standby)");
            // Clear UI fix so Maps/GPS don't show a stale lock.
            GPS_FIX.signal(GpsFix::default());
            // Wait until Settings requests Balanced/High.
            loop {
                let next = GPS_POWER_CMD.wait().await;
                if next != 0 {
                    mode = next.min(2);
                    break;
                }
            }
            // Wake: UART RX activity / resume reading. Re-probe baud after standby.
            locked_baud = false;
            logged_utc = false;
            last_has_fix = false;
            parser = NmeaParser::new();
            probe_started = Instant::now();
            let _ = uart.write_async(&[0x0A]).await; // nudge TX
            esp_println::println!(
                "Metis Mesh OS: GNSS power mode {}",
                if mode == 2 { "High Accuracy" } else { "Balanced" }
            );
            continue;
        }

        match select3(
            uart.read_async(&mut buf),
            Timer::after(Duration::from_secs(1)),
            GPS_POWER_CMD.wait(),
        )
        .await
        {
            Either3::Third(next) => {
                mode = next.min(2);
                if mode == 0 {
                    continue;
                }
            }
            Either3::First(Ok(n)) if n > 0 => {
                let mut updated = None;
                for &b in &buf[..n] {
                    if let Some(fix) = parser.push_byte(b) {
                        if !locked_baud {
                            locked_baud = true;
                            esp_println::println!(
                                "Metis Mesh OS: GNSS NMEA stream locked @ {} baud",
                                BAUD_CANDIDATES[baud_idx]
                            );
                        }
                        if fix.has_fix != last_has_fix && parser.gga_seen() {
                            last_has_fix = fix.has_fix;
                            if fix.has_fix {
                                esp_println::println!(
                                    "Metis Mesh OS: GNSS fix acquired (sats={}, hdop={})",
                                    fix.satellites,
                                    fix.hdop
                                );
                            } else {
                                esp_println::println!("Metis Mesh OS: GNSS fix lost");
                            }
                        }
                        if !logged_utc {
                            if let Some(unix) = fix.utc_unix_secs {
                                logged_utc = true;
                                esp_println::println!(
                                    "Metis Mesh OS: GNSS UTC synced (unix={})",
                                    unix
                                );
                            }
                        }
                        updated = Some(fix);
                    }
                }
                if let Some(fix) = updated {
                    let publish = mode == 2
                        || last_publish.elapsed() >= Duration::from_secs(2)
                        || fix.has_fix != last_has_fix;
                    if publish {
                        last_publish = Instant::now();
                        GPS_FIX.signal(fix);
                    }
                }
                if let Some(sky) = parser.take_skyplot_if_updated() {
                    if mode == 2 || last_sky_publish.elapsed() >= Duration::from_secs(2) {
                        last_sky_publish = Instant::now();
                        GPS_SKYPLOT.signal(sky);
                    }
                }
            }
            Either3::First(Ok(_)) => {
                Timer::after(Duration::from_millis(50)).await;
            }
            Either3::First(Err(_)) => {
                Timer::after(Duration::from_millis(100)).await;
            }
            Either3::Second(()) => {}
        }

        if !locked_baud && probe_started.elapsed() >= Duration::from_secs(3) {
            baud_idx = (baud_idx + 1) % BAUD_CANDIDATES.len();
            let next_baud = BAUD_CANDIDATES[baud_idx];
            if uart
                .apply_config(&UartConfig::default().with_baudrate(next_baud))
                .is_ok()
            {
                parser = NmeaParser::new();
                esp_println::println!("Metis Mesh OS: GNSS probing @ {} baud", next_baud);
            }
            probe_started = Instant::now();
        }
    }
}
