//! T-Deck Plus GNSS receiver driver (`UART1`, `GPIO43` TX / `GPIO44` RX).
//!
//! Auto-detects the factory baud rate: starts at `38400` (u-blox MIA-M10Q on T-Deck Plus)
//! and falls back to `9600` (Quectel L76K) if no checksum-valid NMEA sentence arrives within
//! 3 seconds. Once locked, publishes every [`GpsFix`] (including UTC time) via [`GPS_FIX`].

use embassy_futures::select::{select, Either};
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

const BAUD_CANDIDATES: [u32; 2] = [38_400, 9_600];

#[embassy_executor::task]
pub async fn gps_task(mut uart: Uart<'static, Async>) {
    let mut parser = NmeaParser::new();
    let mut buf = [0u8; 64];
    let mut baud_idx: usize = 0;
    let mut locked_baud = false;
    let mut logged_utc = false;
    let mut last_has_fix = false;
    let mut probe_started = Instant::now();

    loop {
        match select(uart.read_async(&mut buf), Timer::after(Duration::from_secs(1))).await {
            Either::First(Ok(n)) if n > 0 => {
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
                        // Log fix transitions once, from the consolidated parser state, so the
                        // log never disagrees with what the UI shows.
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
                    GPS_FIX.signal(fix);
                }
                if let Some(sky) = parser.take_skyplot_if_updated() {
                    GPS_SKYPLOT.signal(sky);
                }
            }
            Either::First(Ok(_)) => {
                Timer::after(Duration::from_millis(50)).await;
            }
            Either::First(Err(_)) => {
                Timer::after(Duration::from_millis(100)).await;
            }
            Either::Second(()) => {}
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
