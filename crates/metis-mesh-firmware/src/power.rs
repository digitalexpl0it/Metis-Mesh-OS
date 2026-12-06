//! Battery Saver / performance governor.
//!
//! Policy (Settings → Battery Saver):
//! - **OFF (default):** 240 MHz CPU, continuous LoRa RX, 16 ms UI loop when awake.
//! - **ON:** 80 MHz CPU (soft reboot — esp-hal freezes clocks after init),
//!   SX1262 duty-cycle RX (~50% listen), slower loop when the screen is asleep.
//!
//! Boot choreography: cold boot uses the sticky preferred MHz from RTC (or 240
//! when unset after hard power-off, then one pre-curtain soft reboot if Settings
//! disagree). Live Saver toggles soft-reboot and skip the curtain.
//!
//! Continuous RX is forced during Spectrum scans, Discover scans, and a short
//! post-TX window so own-flood echoes are not slept through.
//!
//! Airtime "duty-cycle" KPIs (channel utilization) are unrelated to modem listen mode.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_time::{Duration, Instant};
use esp_hal::clock::CpuClock;
use esp_hal::rtc_cntl::WakeLock;
use esp_println::println;

/// Duty-cycle listen windows when Battery Saver is on (ms).
/// RX ≥ SF7 ~386 ms ToA; 500/500 ≈ 50% listen.
pub const DUTY_RX_MS: u32 = 500;
pub const DUTY_SLEEP_MS: u32 = 500;

/// Keep continuous RX after own TX so repeater echoes / Admin replies land.
pub const POST_TX_CONTINUOUS_MS: u32 = 2_500;

/// UI loop period when screen is asleep and Battery Saver is on.
pub const ASLEEP_SAVER_LOOP_MS: u64 = 200;

/// Preferred / last-applied CPU MHz (0 = unset → 240). Survives soft reboot.
/// Cold boot and Saver toggles both use this directly — no deferred 240→80 reboot
/// after the lock screen (that caused a blank flash and wiped UI state).
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut PREFERRED_CPU_MHZ: u32 = 0;

/// Soft-reboot from a live Saver toggle: skip the boot curtain (user already saw UI).
const FLAG_SKIP_BOOT_UI: u32 = 1 << 0;

#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut BOOT_FLAGS: u32 = 0;

/// MHz this process actually initialized with (`esp_hal::init`).
static ACTUAL_BOOT_MHZ: AtomicU32 = AtomicU32::new(240);

static SAVER_ON: AtomicBool = AtomicBool::new(false);
static FORCE_CONTINUOUS: AtomicBool = AtomicBool::new(false);
static POST_TX_UNTIL_MS: AtomicU32 = AtomicU32::new(0);
static LIGHT_SLEEP_READY: AtomicBool = AtomicBool::new(false);
/// Tracks whether [`WakeLock::acquire`] is held to block auto light sleep.
static LIGHT_SLEEP_GATE_HELD: AtomicBool = AtomicBool::new(false);

/// LoRa listen policy applied by [`crate::radio::Sx1262Radio`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenMode {
    Continuous,
    Duty { rx_ms: u32, sleep_ms: u32 },
}

/// Desired CPU profile for the next steady boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuTarget {
    Perf240,
    Save80,
}

impl CpuTarget {
    pub fn from_saver(saver: bool) -> Self {
        if saver {
            Self::Save80
        } else {
            Self::Perf240
        }
    }

    pub fn mhz(self) -> u32 {
        match self {
            Self::Perf240 => 240,
            Self::Save80 => 80,
        }
    }
}

fn preferred_mhz() -> u32 {
    let mhz = unsafe { PREFERRED_CPU_MHZ };
    if mhz == 0 {
        240
    } else {
        mhz
    }
}

fn set_preferred_mhz(mhz: u32) {
    unsafe {
        PREFERRED_CPU_MHZ = mhz;
    }
}

/// CPU clock for `esp_hal::init` — sticky Saver preference (80 or 240 MHz).
pub fn boot_cpu_clock() -> CpuClock {
    match preferred_mhz() {
        80 => CpuClock::_80MHz,
        160 => CpuClock::_160MHz,
        _ => CpuClock::_240MHz,
    }
}

/// Records the MHz chosen for this boot (call immediately after `boot_cpu_clock`).
pub fn note_actual_boot_mhz(clock: CpuClock) {
    let mhz = match clock {
        CpuClock::_80MHz => 80,
        CpuClock::_160MHz => 160,
        _ => 240,
    };
    ACTUAL_BOOT_MHZ.store(mhz, Ordering::Relaxed);
}

/// Soft-reboot after a CPU change: skip the curtain (already shown at 240 MHz).
pub fn take_skip_boot_ui() -> bool {
    let flags = unsafe { BOOT_FLAGS };
    if (flags & FLAG_SKIP_BOOT_UI) != 0 {
        unsafe {
            BOOT_FLAGS = flags & !FLAG_SKIP_BOOT_UI;
        }
        true
    } else {
        false
    }
}

/// Applies Battery Saver RAM policy and sticky preferred MHz.
///
/// Returns `true` when a soft reboot is needed so the running CPU matches
/// the preference (esp-hal freezes clocks after init).
pub fn apply_from_settings(saver: bool) -> bool {
    SAVER_ON.store(saver, Ordering::Relaxed);
    let want = CpuTarget::from_saver(saver).mhz();
    set_preferred_mhz(want);
    let have = ACTUAL_BOOT_MHZ.load(Ordering::Relaxed);
    if want != have {
        println!(
            "Metis Mesh OS: power: CPU {}→{} MHz requires reboot (Battery Saver={})",
            have, want, saver
        );
        true
    } else {
        println!(
            "Metis Mesh OS: power: Battery Saver={} (CPU {} MHz, listen={:?})",
            saver,
            have,
            desired_listen_mode()
        );
        false
    }
}

/// Whether Battery Saver is currently asserted in RAM (mirrors Settings).
#[inline]
pub fn battery_saver_on() -> bool {
    SAVER_ON.load(Ordering::Relaxed)
}

/// Desired LoRa listen mode ignoring temporary continuous overrides.
pub fn base_listen_mode() -> ListenMode {
    if battery_saver_on() {
        ListenMode::Duty {
            rx_ms: DUTY_RX_MS,
            sleep_ms: DUTY_SLEEP_MS,
        }
    } else {
        ListenMode::Continuous
    }
}

/// Effective listen mode (continuous while Spectrum/Discover/post-TX override).
pub fn desired_listen_mode() -> ListenMode {
    if FORCE_CONTINUOUS.load(Ordering::Relaxed) {
        return ListenMode::Continuous;
    }
    let until = POST_TX_UNTIL_MS.load(Ordering::Relaxed);
    if until != 0 {
        let now = Instant::now().as_millis() as u32;
        if now < until {
            return ListenMode::Continuous;
        }
        POST_TX_UNTIL_MS.store(0, Ordering::Relaxed);
    }
    base_listen_mode()
}

/// Call after own LoRa TX completes.
pub fn note_tx_done() {
    let until = (Instant::now().as_millis() as u32).saturating_add(POST_TX_CONTINUOUS_MS);
    POST_TX_UNTIL_MS.store(until.max(1), Ordering::Relaxed);
}

/// Force continuous RX (Spectrum / Discover). Nested callers share a latch.
pub fn set_force_continuous(on: bool) {
    FORCE_CONTINUOUS.store(on, Ordering::Relaxed);
}

/// UI loop sleep duration for this frame.
pub fn loop_delay_ms(screen_asleep: bool) -> u64 {
    if screen_asleep && battery_saver_on() {
        ASLEEP_SAVER_LOOP_MS
    } else {
        16
    }
}

/// Duration helper for Embassy timers.
#[inline]
pub fn loop_delay(screen_asleep: bool) -> Duration {
    Duration::from_millis(loop_delay_ms(screen_asleep))
}

/// Whether esp-rtos auto light sleep is allowed.
pub fn light_sleep_permitted(wifi_on: bool, bt_on: bool, screen_asleep: bool) -> bool {
    LIGHT_SLEEP_READY.load(Ordering::Relaxed)
        && battery_saver_on()
        && screen_asleep
        && !wifi_on
        && !bt_on
}

/// Arm the light-sleep path once wake GPIOs / peripherals are ready.
pub fn set_light_sleep_ready(ready: bool) {
    LIGHT_SLEEP_READY.store(ready, Ordering::Relaxed);
}

/// Hold / release the system WakeLock so the idle hook may enter light sleep.
pub fn sync_light_sleep_gate(permit: bool) {
    if permit {
        if LIGHT_SLEEP_GATE_HELD.swap(false, Ordering::AcqRel) {
            WakeLock::release();
        }
    } else if !LIGHT_SLEEP_GATE_HELD.swap(true, Ordering::AcqRel) {
        WakeLock::acquire();
    }
}

/// Hold this around SPI / flash / LCD work so the idle hook does not light-sleep mid-bus.
pub struct BusyGuard {
    _lock: WakeLock,
}

impl BusyGuard {
    pub fn acquire() -> Self {
        Self {
            _lock: WakeLock::new(),
        }
    }
}

/// Runs `f` while holding a WakeLock (CPU boost slot).
///
/// True runtime 80↔240 MHz switching is not available after `esp_hal::init`
/// (clocks are frozen). In Saver mode the device already rebooted to 80 MHz;
/// this still prevents light sleep during heavy work.
pub fn with_boost<R>(f: impl FnOnce() -> R) -> R {
    let _guard = BusyGuard::acquire();
    f()
}

/// Soft-reboot into the sticky preferred CPU MHz.
///
/// `skip_boot_ui`: set for live Saver toggles (user already saw the shell). Leave
/// clear for a one-shot cold-boot alignment so the curtain still runs once.
pub fn reboot_for_cpu_change(skip_boot_ui: bool) -> ! {
    if skip_boot_ui {
        unsafe {
            BOOT_FLAGS |= FLAG_SKIP_BOOT_UI;
        }
    }
    println!(
        "Metis Mesh OS: power: rebooting to apply CPU {} MHz…",
        preferred_mhz()
    );
    let delay = esp_hal::delay::Delay::new();
    delay.delay_millis(80);
    esp_hal::system::software_reset()
}

/// Take the system wake-lock at boot so light sleep stays off until gated.
pub fn hold_awake_until_ready() {
    sync_light_sleep_gate(false);
}
