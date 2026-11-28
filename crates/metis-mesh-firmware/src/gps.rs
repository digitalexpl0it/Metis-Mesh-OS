//! T-Deck Plus GNSS receiver driver (`UART1`, `GPIO43` TX / `GPIO44` RX, 9600 baud).
//!
//! Reads NMEA 0183 sentences asynchronously from the onboard u-blox MIA-M10Q / Quectel L76K
//! module and publishes the latest [`GpsFix`] to the main loop via [`GPS_FIX`].

use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, Timer};
use esp_hal::{
    uart::{UartRx, Uart},
    Async,
};
use metis_mesh_core::gps::{GpsFix, NmeaParser};

/// Latest decoded GNSS fix published by [`gps_task`].
pub static GPS_FIX: Signal<CriticalSectionRawMutex, GpsFix> = Signal::new();

#[embassy_executor::task]
pub async fn gps_task(uart: Uart<'static, Async>) {
    let (mut rx, _tx) = uart.split();
    let mut parser = NmeaParser::new();
    let mut buf = [0u8; 64];

    loop {
        match rx.read_async(&mut buf).await {
            Ok(n) if n > 0 => {
                let mut updated = None;
                for &b in &buf[..n] {
                    if let Some(fix) = parser.push_byte(b) {
                        updated = Some(fix);
                    }
                }
                if let Some(fix) = updated {
                    GPS_FIX.signal(fix);
                }
            }
            Ok(_) => {
                Timer::after(Duration::from_millis(50)).await;
            }
            Err(_) => {
                Timer::after(Duration::from_millis(200)).await;
            }
        }
    }
}

/// Keep `UartRx` imported cleanly if needed by future extensions.
#[allow(dead_code)]
fn _assert_uart_rx_type(_: &UartRx<'static, Async>) {}
