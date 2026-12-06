//! Hardware RNG hygiene for key material.
//!
//! ESP32-S3 `Rng` mixes the SAR ADC into the entropy pool while ADC1 is
//! enabled. Identity, private-channel secrets, backup salts, and xfer nonces
//! must therefore be drawn only after the battery ADC pin is configured
//! (see `main` step 6). This is **not** a certified TRNG — see SPEC §4 — and
//! does not require Wi-Fi/BT radios (often still off at first-boot keygen).

use core::sync::atomic::{AtomicBool, Ordering};

use esp_hal::rng::Rng;
use rand_core::RngCore;

static ADC_READY_FOR_RNG: AtomicBool = AtomicBool::new(false);

/// Call once after `Adc::new` + battery pin enable so keygen paths can assert ordering.
pub fn mark_adc_ready() {
    ADC_READY_FOR_RNG.store(true, Ordering::Release);
}

/// Returns whether the battery ADC has been brought up for entropy mixing.
pub fn adc_ready() -> bool {
    ADC_READY_FOR_RNG.load(Ordering::Acquire)
}

/// Fill `out` from the hardware RNG. Panics in debug if ADC was not marked ready.
pub fn fill_bytes(out: &mut [u8]) {
    debug_assert!(
        adc_ready(),
        "hw_rng::fill_bytes called before battery ADC enable"
    );
    Rng::new().fill_bytes(out);
}
