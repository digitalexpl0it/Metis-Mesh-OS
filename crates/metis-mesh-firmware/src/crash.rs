//! Panic handler, crash record, and render-loop watchdog.
//!
//! A frozen screen is the worst failure on a handheld: the user can't tell whether an update
//! is still running or the device is dead. So:
//!
//! - A panic (Rust panics and CPU exceptions both end up here) prints the message and the
//!   backtrace over USB serial, keeps a short summary in RTC RAM, and restarts the device.
//! - A TIMG1 watchdog, fed once per render-loop pass and by long flash/SD jobs, restarts the
//!   device if the loop stops for [`WATCHDOG_TIMEOUT_S`]. [`set_stage`] breadcrumbs record
//!   what the loop was doing so the report can name it.
//!
//! The next boot turns either into a one-time notice via [`take_boot_report`]. RTC RAM
//! survives software and watchdog resets but not a power cut, so a cold boot reports nothing.

use alloc::format;
use alloc::string::String;
use core::cell::RefCell;
use core::fmt::Write;
use core::ptr::{addr_of, addr_of_mut};
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_sync::blocking_mutex::{raw::CriticalSectionRawMutex, Mutex as BlockingMutex};
use esp_hal::rtc_cntl::SocResetReason;
use esp_hal::timer::timg::{MwdtStage, Wdt};
use esp_println::println;

/// Render-loop stall that counts as a hang. Normal passes take 16–200 ms; the longest
/// legitimate blocking jobs (SD format, large flash writes) feed the watchdog as they go.
pub const WATCHDOG_TIMEOUT_S: u64 = 45;

const CRASH_MAGIC: u32 = 0x4D4D_4352; // "MMCR"
const TEXT_CAP: usize = 160;
const STAGE_CAP: usize = 24;

#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut CRASH_MAGIC_W: u32 = 0;
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut CRASH_LEN: u32 = 0;
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut CRASH_CRC: u32 = 0;
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut CRASH_TEXT: [u8; TEXT_CAP] = [0; TEXT_CAP];
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut STAGE_LEN: u32 = 0;
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut STAGE_TEXT: [u8; STAGE_CAP] = [0; STAGE_CAP];

type LoopWatchdog = Wdt<esp_hal::peripherals::TIMG1<'static>>;

static WATCHDOG: BlockingMutex<CriticalSectionRawMutex, RefCell<Option<LoopWatchdog>>> =
    BlockingMutex::new(RefCell::new(None));

/// Arms the render-loop watchdog. Call right before entering the loop.
pub fn start_watchdog(mut wdt: LoopWatchdog) {
    wdt.set_timeout(
        MwdtStage::Stage0,
        esp_hal::time::Duration::from_secs(WATCHDOG_TIMEOUT_S),
    );
    wdt.enable();
    wdt.feed();
    WATCHDOG.lock(|cell| *cell.borrow_mut() = Some(wdt));
    println!("Metis Mesh OS: render-loop watchdog armed ({WATCHDOG_TIMEOUT_S} s)");
}

/// Resets the watchdog countdown. Cheap; safe to call from blocking flash/SD loops.
pub fn feed_watchdog() {
    WATCHDOG.lock(|cell| {
        if let Some(wdt) = cell.borrow_mut().as_mut() {
            wdt.feed();
        }
    });
}

/// Records what the render loop is doing, for the report after a watchdog reset.
#[inline(never)]
pub fn set_stage(stage: &'static str) {
    let bytes = stage.as_bytes();
    let n = bytes.len().min(STAGE_CAP);
    // SAFETY: single-core writer (render loop / panic handler); RTC RAM is plain memory.
    unsafe {
        (&mut *addr_of_mut!(STAGE_TEXT))[..n].copy_from_slice(&bytes[..n]);
        STAGE_LEN = n as u32;
    }
}

/// Returns the one-time notice for this boot, if the last reset was a crash or a hang, and
/// clears the record so it is shown only once.
///
/// Must run after the heap allocators are registered. The records are copied out and
/// cleared before anything allocates, so a failure here cannot repeat on the next boot.
pub fn take_boot_report() -> Option<String> {
    let reason = esp_hal::system::reset_reason();
    let mut panic_buf = [0u8; TEXT_CAP];
    let mut stage_buf = [0u8; STAGE_CAP];
    // SAFETY: called once at boot, before the render loop or panic handler can write.
    let (panic_len, stage_len) = unsafe {
        let p = copy_panic_record(&mut panic_buf);
        let s = copy_stage(&mut stage_buf);
        CRASH_MAGIC_W = 0;
        CRASH_LEN = 0;
        STAGE_LEN = 0;
        (p, s)
    };
    if panic_len > 0 {
        let text = utf8_prefix(&panic_buf[..panic_len]);
        println!("Metis Mesh OS: last restart was a crash: {text}");
        return Some(format!("Restarted after an error: {text}"));
    }
    if matches!(
        reason,
        Some(SocResetReason::CoreMwdt1 | SocResetReason::CpuMwdt1)
    ) {
        let what = match utf8_prefix(&stage_buf[..stage_len]) {
            "" => "unknown",
            s => s,
        };
        println!("Metis Mesh OS: last restart was the render-loop watchdog (stage {what})");
        return Some(format!(
            "Restarted because the screen stopped responding (during {what})."
        ));
    }
    None
}

/// Copies a valid panic record into `out`; returns its length (0 when absent or corrupt).
unsafe fn copy_panic_record(out: &mut [u8; TEXT_CAP]) -> usize {
    let (magic, len, crc) = unsafe { (CRASH_MAGIC_W, CRASH_LEN as usize, CRASH_CRC) };
    if magic != CRASH_MAGIC || len == 0 || len > TEXT_CAP {
        return 0;
    }
    let text = unsafe { &(&*addr_of!(CRASH_TEXT))[..len] };
    if metis_mesh_core::crc::crc32(text) != crc {
        return 0;
    }
    out[..len].copy_from_slice(text);
    len
}

/// Copies the last stage label into `out`; returns its length (0 when absent).
unsafe fn copy_stage(out: &mut [u8; STAGE_CAP]) -> usize {
    let len = unsafe { STAGE_LEN as usize };
    if len == 0 || len > STAGE_CAP {
        return 0;
    }
    out[..len].copy_from_slice(unsafe { &(&*addr_of!(STAGE_TEXT))[..len] });
    len
}

/// Longest valid UTF-8 prefix (the record may cut a multi-byte character).
fn utf8_prefix(bytes: &[u8]) -> &str {
    match core::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => core::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or(""),
    }
}

/// Fixed-capacity `fmt::Write` sink; extra output is dropped, never allocated.
struct FixedBuf<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl Write for FixedBuf<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let room = self.buf.len() - self.len;
        let n = s.len().min(room);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

fn record_panic(info: &core::panic::PanicInfo<'_>) {
    // SAFETY: the panic handler runs once (re-entry resets immediately) with no other writer.
    unsafe {
        let buf = &mut *addr_of_mut!(CRASH_TEXT);
        let mut out = FixedBuf { buf, len: 0 };
        let _ = write!(out, "{}", info.message());
        if let Some(loc) = info.location() {
            let file = loc.file().rsplit('/').next().unwrap_or(loc.file());
            let _ = write!(out, " ({file}:{})", loc.line());
        }
        let len = out.len;
        CRASH_LEN = len as u32;
        CRASH_CRC = metis_mesh_core::crc::crc32(&(&*addr_of!(CRASH_TEXT))[..len]);
        CRASH_MAGIC_W = CRASH_MAGIC;
    }
}

#[panic_handler]
fn on_panic(info: &core::panic::PanicInfo<'_>) -> ! {
    static IN_PANIC: AtomicBool = AtomicBool::new(false);
    if IN_PANIC.swap(true, Ordering::SeqCst) {
        esp_hal::system::software_reset();
    }
    println!("\n====================== PANIC ======================");
    println!("{info}");
    println!("\nBacktrace:");
    for frame in esp_backtrace::Backtrace::capture().frames() {
        println!("0x{:x}", frame.program_counter());
    }
    record_panic(info);
    println!("Metis Mesh OS: restarting after panic");
    esp_hal::system::software_reset()
}
