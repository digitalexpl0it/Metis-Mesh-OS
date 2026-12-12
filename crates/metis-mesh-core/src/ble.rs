//! Pure `no_std` Bluetooth LE advertising & HCI LE Advertising Report helpers.
//!
//! Kept in `metis-mesh-core` so every AD-structure encoder and HCI event parser is host-tested
//! without needing an ESP32-S3 radio. The firmware's `wireless.rs` drives `esp-wifi`'s
//! `BleConnector` with raw HCI commands and feeds received events here.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Maximum length of a legacy BLE Advertising Data or Scan Response payload.
pub const MAX_ADV_LEN: usize = 31;

/// MetisMesh contact-transfer (Xfer) GATT service UUID, canonical string form.
/// The Contact characteristic is `...6c02`, the Status characteristic `...6c03`.
pub const XFER_SERVICE_UUID: &str = "3f6a1c8e-9d4b-4e7a-b2c5-8d1f0a9e6c01";
/// Xfer Contact characteristic (sender writes one contact envelope here).
pub const XFER_CONTACT_UUID: &str = "3f6a1c8e-9d4b-4e7a-b2c5-8d1f0a9e6c02";
/// Xfer Status characteristic (receiver notifies 1 = accepted, 2 = declined).
pub const XFER_STATUS_UUID: &str = "3f6a1c8e-9d4b-4e7a-b2c5-8d1f0a9e6c03";

/// Xfer service UUID in BLE little-endian wire order (for AD payloads).
pub const XFER_SERVICE_UUID_LE: [u8; 16] = [
    0x01, 0x6C, 0x9E, 0x0A, 0x1F, 0x8D, 0xC5, 0xB2,
    0x7A, 0x4E, 0x4B, 0x9D, 0x8E, 0x1C, 0x6A, 0x3F,
];

/// Framework chunked file-transfer GATT service (API v2.3 / `perm::BLE_XFER`).
/// Control characteristic `…6d02`, Data characteristic `…6d03`.
pub const FXFER_SERVICE_UUID: &str = "3f6a1c8e-9d4b-4e7a-b2c5-8d1f0a9e6d01";
pub const FXFER_CONTROL_UUID: &str = "3f6a1c8e-9d4b-4e7a-b2c5-8d1f0a9e6d02";
pub const FXFER_DATA_UUID: &str = "3f6a1c8e-9d4b-4e7a-b2c5-8d1f0a9e6d03";

/// File-xfer service UUID in BLE little-endian wire order.
pub const FXFER_SERVICE_UUID_LE: [u8; 16] = [
    0x01, 0x6D, 0x9E, 0x0A, 0x1F, 0x8D, 0xC5, 0xB2,
    0x7A, 0x4E, 0x4B, 0x9D, 0x8E, 0x1C, 0x6A, 0x3F,
];

/// MeshCore / Nordic UART Service (NUS) 128-bit UUID (`6E400001-B5A3-F393-E0A9-E50E24DCCA9E`),
/// stored in BLE little-endian wire order.
pub const NUS_SERVICE_UUID_LE: [u8; 16] = [
    0x9E, 0xCA, 0xDC, 0x24, 0x0E, 0xE5, 0xA9, 0xE0,
    0x93, 0xF3, 0xA3, 0xB5, 0x01, 0x00, 0x40, 0x6E,
];

/// AD Type: Flags (LE General Discoverable + BR/EDR Not Supported).
const AD_FLAGS: u8 = 0x01;
/// AD Type: Incomplete List of 128-bit Service Class UUIDs.
const AD_UUID128_INCOMPLETE: u8 = 0x06;
/// AD Type: Complete List of 128-bit Service Class UUIDs.
const AD_UUID128_COMPLETE: u8 = 0x07;
/// AD Type: Shortened Local Name.
const AD_NAME_SHORT: u8 = 0x08;
/// AD Type: Complete Local Name.
const AD_NAME_COMPLETE: u8 = 0x09;

/// Parsed fields from one BLE advertising payload.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedAdv {
    pub name: Option<String>,
    pub has_nus_service: bool,
    /// True if the device advertises the MetisMesh contact-transfer service
    /// (i.e. it is sitting on the Transfer Receive screen).
    pub has_xfer_service: bool,
    /// True if the device advertises the framework file-xfer service.
    pub has_fxfer_service: bool,
}

/// One discovered BLE device from an HCI `LE Advertising Report` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BleScanReport {
    /// 6-byte Bluetooth device address in standard MSB-first display order.
    pub addr: [u8; 6],
    /// RSSI in dBm (typical range -100..=-20; 127 means unavailable).
    pub rssi: i8,
    /// Complete or shortened local name, if present in the AD payload.
    pub name: Option<String>,
    /// True if the device advertises the Nordic UART / MeshCore companion UUID.
    pub has_nus_service: bool,
    /// True if the device advertises the MetisMesh contact-transfer service.
    pub has_xfer_service: bool,
    /// True if the device advertises the framework file-xfer service.
    pub has_fxfer_service: bool,
}

/// Formats a 6-byte MSB-first MAC address as `"AA:BB:CC:DD:EE:FF"`.
pub fn format_mac(addr: &[u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        addr[0], addr[1], addr[2], addr[3], addr[4], addr[5]
    )
}

/// Builds a legacy BLE Advertising Data payload (<= 31 bytes) containing:
/// - Flags: LE General Discoverable Mode | BR/EDR Not Supported (`0x06`)
/// - Complete (or Shortened if truncated) Local Name.
///
/// Returns `(buffer, used_len)` ready for `HCI_LE_Set_Advertising_Data`.
pub fn build_adv_payload(device_name: &str) -> ([u8; MAX_ADV_LEN], u8) {
    let mut buf = [0u8; MAX_ADV_LEN];
    // Flags AD structure: [len=2, type=0x01, value=0x06]
    buf[0] = 2;
    buf[1] = AD_FLAGS;
    buf[2] = 0x06;
    let mut pos = 3usize;

    let name = if device_name.trim().is_empty() {
        "MetisMesh"
    } else {
        device_name.trim()
    };
    // Remaining budget for name bytes: MAX_ADV_LEN - pos - 2 (len + type).
    let max_name = MAX_ADV_LEN.saturating_sub(pos + 2);
    let truncated = name.len() > max_name;
    let slice = truncate_utf8(name, max_name);
    if !slice.is_empty() {
        buf[pos] = (1 + slice.len()) as u8;
        buf[pos + 1] = if truncated {
            AD_NAME_SHORT
        } else {
            AD_NAME_COMPLETE
        };
        buf[pos + 2..pos + 2 + slice.len()].copy_from_slice(slice.as_bytes());
        pos += 2 + slice.len();
    }

    (buf, pos as u8)
}

/// Builds a legacy BLE Scan Response payload advertising the MeshCore / Nordic UART
/// 128-bit service UUID so companion mobile apps can discover this node.
///
/// Returns `(buffer, used_len)` ready for `HCI_LE_Set_Scan_Response_Data`.
pub fn build_nus_scan_rsp() -> ([u8; MAX_ADV_LEN], u8) {
    let mut buf = [0u8; MAX_ADV_LEN];
    // [len=17, type=0x07 (Complete 128-bit UUIDs), 16 UUID bytes]
    buf[0] = 17;
    buf[1] = AD_UUID128_COMPLETE;
    buf[2..18].copy_from_slice(&NUS_SERVICE_UUID_LE);
    (buf, 18)
}

/// Builds a legacy BLE Scan Response payload advertising the MetisMesh
/// contact-transfer service UUID, used while the Transfer Receive screen is open
/// so senders can find this device (and only this kind of device).
///
/// Returns `(buffer, used_len)` ready for `HCI_LE_Set_Scan_Response_Data`.
pub fn build_xfer_scan_rsp() -> ([u8; MAX_ADV_LEN], u8) {
    let mut buf = [0u8; MAX_ADV_LEN];
    // [len=17, type=0x07 (Complete 128-bit UUIDs), 16 UUID bytes]
    buf[0] = 17;
    buf[1] = AD_UUID128_COMPLETE;
    buf[2..18].copy_from_slice(&XFER_SERVICE_UUID_LE);
    (buf, 18)
}

/// Scan Response advertising the framework file-xfer service UUID.
pub fn build_fxfer_scan_rsp() -> ([u8; MAX_ADV_LEN], u8) {
    let mut buf = [0u8; MAX_ADV_LEN];
    buf[0] = 17;
    buf[1] = AD_UUID128_COMPLETE;
    buf[2..18].copy_from_slice(&FXFER_SERVICE_UUID_LE);
    (buf, 18)
}

/// Parses BLE AD structures from raw advertising or scan-response data.
/// Never panics on malformed or truncated frames.
pub fn parse_adv_data(data: &[u8]) -> ParsedAdv {
    let mut out = ParsedAdv::default();
    let mut i = 0usize;
    while i < data.len() {
        let len = data[i] as usize;
        if len == 0 {
            break;
        }
        let end = i.saturating_add(1).saturating_add(len);
        if end > data.len() {
            break;
        }
        let ad_type = data[i + 1];
        let val = &data[i + 2..end];
        match ad_type {
            AD_NAME_COMPLETE | AD_NAME_SHORT => {
                if let Ok(s) = core::str::from_utf8(val) {
                    let trimmed = s.trim();
                    if !trimmed.is_empty()
                        && (out.name.is_none() || ad_type == AD_NAME_COMPLETE)
                    {
                        out.name = Some(String::from(trimmed));
                    }
                }
            }
            AD_UUID128_COMPLETE | AD_UUID128_INCOMPLETE => {
                for chunk in val.chunks_exact(16) {
                    if chunk == NUS_SERVICE_UUID_LE {
                        out.has_nus_service = true;
                    }
                    if chunk == XFER_SERVICE_UUID_LE {
                        out.has_xfer_service = true;
                    }
                    if chunk == FXFER_SERVICE_UUID_LE {
                        out.has_fxfer_service = true;
                    }
                }
            }
            _ => {}
        }
        i = end;
    }
    out
}

/// Parses the parameter payload of an HCI `LE Meta Event` (`event_code = 0x3E`), specifically
/// `Subevent_Code = 0x02` (`HCI_LE_Advertising_Report`).
///
/// `params` starts at `Subevent_Code` (i.e. right after `[0x04, 0x3E, param_len]`).
/// Returns all valid reports contained in the event.
pub fn parse_le_adv_report_event(params: &[u8]) -> Vec<BleScanReport> {
    let mut out = Vec::new();
    // Minimum header: subevent (1) + num_reports (1)
    if params.len() < 2 || params[0] != 0x02 {
        return out;
    }
    let num_reports = params[1] as usize;
    let mut off = 2usize;

    for _ in 0..num_reports {
        // event_type (1) + addr_type (1) + addr (6) + data_len (1) = 9 bytes
        if off + 9 > params.len() {
            break;
        }
        let raw_addr = &params[off + 2..off + 8];
        // HCI sends BD_ADDR little-endian; flip to standard MSB-first display order.
        let addr = [
            raw_addr[5],
            raw_addr[4],
            raw_addr[3],
            raw_addr[2],
            raw_addr[1],
            raw_addr[0],
        ];
        let data_len = params[off + 8] as usize;
        let data_start = off + 9;
        let data_end = data_start.saturating_add(data_len);
        // Followed by 1-byte signed RSSI.
        if data_end + 1 > params.len() {
            break;
        }
        let parsed = parse_adv_data(&params[data_start..data_end]);
        let rssi = params[data_end] as i8;
        out.push(BleScanReport {
            addr,
            rssi,
            name: parsed.name,
            has_nus_service: parsed.has_nus_service,
            has_xfer_service: parsed.has_xfer_service,
            has_fxfer_service: parsed.has_fxfer_service,
        });
        off = data_end + 1;
    }

    out
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adv_payload_round_trips_name_and_truncates_long_names() {
        let (buf, len) = build_adv_payload("Metis-TDeck");
        assert!(len as usize <= MAX_ADV_LEN);
        let parsed = parse_adv_data(&buf[..len as usize]);
        assert_eq!(parsed.name.as_deref(), Some("Metis-TDeck"));

        let long_name = "ThisIsAVeryLongMetisMeshNodeNameBeyondThirtyOneBytes";
        let (buf, len) = build_adv_payload(long_name);
        assert!(len as usize <= MAX_ADV_LEN);
        let parsed = parse_adv_data(&buf[..len as usize]);
        assert!(parsed.name.as_deref().unwrap().len() <= 26);
    }

    #[test]
    fn nus_scan_response_is_recognized() {
        let (buf, len) = build_nus_scan_rsp();
        let parsed = parse_adv_data(&buf[..len as usize]);
        assert!(parsed.has_nus_service);
        assert!(!parsed.has_xfer_service);
    }

    #[test]
    fn xfer_scan_response_is_recognized() {
        let (buf, len) = build_xfer_scan_rsp();
        let parsed = parse_adv_data(&buf[..len as usize]);
        assert!(parsed.has_xfer_service);
        assert!(!parsed.has_nus_service);
        assert!(!parsed.has_fxfer_service);
    }

    #[test]
    fn fxfer_scan_response_is_recognized() {
        let (buf, len) = build_fxfer_scan_rsp();
        let parsed = parse_adv_data(&buf[..len as usize]);
        assert!(parsed.has_fxfer_service);
        assert!(!parsed.has_xfer_service);
        assert!(!parsed.has_nus_service);
    }

    #[test]
    fn parses_hci_le_advertising_report_and_reverses_mac() {
        let (adv, adv_len) = build_adv_payload("Pixel-9");
        let mut params = Vec::new();
        params.push(0x02); // Subevent: LE Advertising Report
        params.push(1); // Num_Reports
        params.push(0x00); // ADV_IND
        params.push(0x01); // Random address
        params.extend_from_slice(&[0x66, 0x55, 0x44, 0x33, 0x22, 0x11]); // LE MAC
        params.push(adv_len);
        params.extend_from_slice(&adv[..adv_len as usize]);
        params.push((-58i8) as u8);

        let reports = parse_le_adv_report_event(&params);
        assert_eq!(reports.len(), 1);
        assert_eq!(format_mac(&reports[0].addr), "11:22:33:44:55:66");
        assert_eq!(reports[0].rssi, -58);
        assert_eq!(reports[0].name.as_deref(), Some("Pixel-9"));
    }

    #[test]
    fn malformed_adv_and_truncated_hci_never_panic() {
        assert_eq!(parse_adv_data(&[0xFF, 0x09, b'A']), ParsedAdv::default());
        assert!(parse_le_adv_report_event(&[]).is_empty());
        assert!(parse_le_adv_report_event(&[0x02, 2, 0, 0, 1, 2]).is_empty());
    }
}
