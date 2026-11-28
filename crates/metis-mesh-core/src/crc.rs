//! CRC-32 helpers (reflected polynomial `0xEDB88320`, the same family used by zlib,
//! Ethernet, and the ESP-IDF ROM).
//!
//! Two flavours are exposed because the on-flash formats need different ones:
//! * [`crc32`] is the standard checksum (initial value and final XOR both `0xFFFF_FFFF`).
//! * [`crc32_raw`] has no final XOR. The ESP-IDF OTA data partition uses this variant
//!   (`esp_rom_crc32_le(UINT32_MAX, ...)`), so OTA entries must use it too.

const POLY: u32 = 0xEDB8_8320;

/// Running CRC without the final XOR. Start with `init = 0xFFFF_FFFF` for a fresh checksum.
pub fn crc32_raw(init: u32, data: &[u8]) -> u32 {
    let mut crc = init;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ POLY } else { crc >> 1 };
        }
    }
    crc
}

/// Standard CRC-32 of `data`.
pub fn crc32(data: &[u8]) -> u32 {
    !crc32_raw(0xFFFF_FFFF, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_standard_check_value() {
        // Well-known check value for CRC-32/ISO-HDLC.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn raw_variant_is_standard_without_final_xor() {
        let data = b"metis";
        assert_eq!(!crc32_raw(0xFFFF_FFFF, data), crc32(data));
    }
}
