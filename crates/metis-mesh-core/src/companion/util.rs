use alloc::string::String;
use alloc::vec::Vec;

/// Appends `s` padded with zeros to exactly `width` bytes, truncated on a char boundary.
pub(crate) fn push_fixed_str(out: &mut Vec<u8>, s: &str, width: usize) {
    let text = truncate_utf8(s, width);
    out.extend_from_slice(text.as_bytes());
    for _ in text.len()..width {
        out.push(0);
    }
}

/// Returns the longest prefix of `s` that fits in `max_bytes` and ends on a char boundary.
pub(crate) fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub(crate) fn read_u32_le(buf: &[u8]) -> Option<u32> {
    if buf.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]))
}

pub(crate) fn read_i32_le(buf: &[u8]) -> Option<i32> {
    read_u32_le(buf).map(|v| v as i32)
}

pub(crate) fn name_from_fixed32(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    alloc::string::String::from_utf8_lossy(&bytes[..end.min(bytes.len())]).into_owned()
}