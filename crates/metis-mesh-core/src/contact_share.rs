//! Official MeshCore contact share URI helpers (`no_std` + `alloc`).
//!
//! Format (MeshCore / WadaMesh):
//! `meshcore://contact/add?name=<encoded>&public_key=<64 lowercase hex>&type=1`

use alloc::string::String;

/// Builds the official MeshCore contact-add share URI for QR / paste.
///
/// `public_key_hex` may be upper or lower case; the URI always emits lowercase.
/// Spaces in `name` become `%20` (and `_` is left as-is for MeshCore legacy).
pub fn contact_share_uri(name: &str, public_key_hex: &str) -> String {
    let mut out = String::with_capacity(40 + name.len() * 3 + public_key_hex.len());
    out.push_str("meshcore://contact/add?name=");
    encode_share_name(name, &mut out);
    out.push_str("&public_key=");
    for b in public_key_hex.as_bytes() {
        out.push(ascii_lower_hex(*b));
    }
    out.push_str("&type=1");
    out
}

fn encode_share_name(name: &str, out: &mut String) {
    for b in name.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*b as char);
            }
            b' ' => out.push_str("%20"),
            c => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(c >> 4) as usize] as char);
                out.push(HEX[(c & 0x0F) as usize] as char);
            }
        }
    }
}

#[inline]
fn ascii_lower_hex(b: u8) -> char {
    match b {
        b'A'..=b'F' => (b + 32) as char,
        b'a'..=b'f' | b'0'..=b'9' => b as char,
        // Non-hex input is rare (caller bug); keep a printable placeholder.
        _ => '0',
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_official_lowercase_pubkey_uri() {
        let key = "7C1D9E02A4B84F6C8D0E3A5B7C9D1F207C1D9E02A4B84F6C8D0E3A5B7C9D1F20";
        let uri = contact_share_uri("Metis", key);
        assert_eq!(
            uri,
            "meshcore://contact/add?name=Metis&public_key=7c1d9e02a4b84f6c8d0e3a5b7c9d1f207c1d9e02a4b84f6c8d0e3a5b7c9d1f20&type=1"
        );
    }

    #[test]
    fn percent_encodes_spaces_in_name() {
        let key = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let uri = contact_share_uri("John Doe", key);
        assert!(uri.contains("name=John%20Doe"));
        assert!(uri.ends_with("&type=1"));
    }
}
