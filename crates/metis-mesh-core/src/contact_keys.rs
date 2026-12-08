//! Shared contact public-key matching policy.
//!
//! MeshCore advertises an 8-byte node-id prefix; the UI historically keyed on the
//! first 4 bytes (`node_id`). Security-sensitive paths must never merge two
//! **full** keys that only share a prefix (impersonation). Prefix-only
//! placeholders (bytes 8..31 all zero) may upgrade to a matching full key.

/// Result of comparing a stored key against a candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyMatch {
    /// Full 32-byte equality.
    Exact,
    /// Stored row is a prefix-only placeholder for the candidate's 8-byte prefix.
    PrefixUpgrade,
}

/// True when bytes 8..31 are not all zero (a full MeshCore public key, not a
/// Discover/prefix placeholder).
#[inline]
pub fn pubkey_is_full(pk: &[u8; 32]) -> bool {
    pk[8..].iter().any(|&b| b != 0)
}

/// Deterministic positive `node_id` from the first 4 LE pubkey bytes
/// (`wrapping_abs`), matching [`crate::records::StoredContact::node_id`].
#[inline]
pub fn node_id_from_pubkey(pk: &[u8; 32]) -> i32 {
    i32::from_le_bytes([pk[0], pk[1], pk[2], pk[3]]).wrapping_abs()
}

/// 8-byte MeshCore node-id prefix.
#[inline]
pub fn pubkey_prefix(pk: &[u8; 32]) -> [u8; 8] {
    let mut out = [0u8; 8];
    out.copy_from_slice(&pk[..8]);
    out
}

/// Lowercase hex encoding of the 8-byte prefix (16 chars).
pub fn pubkey_prefix_hex(pk: &[u8; 32]) -> alloc::string::String {
    bytes_to_hex_lower(&pk[..8])
}

/// Parse a 16-char hex prefix into 8 bytes.
pub fn parse_pubkey_prefix_hex(s: &str) -> Option<[u8; 8]> {
    let s = s.trim();
    if s.len() != 16 {
        return None;
    }
    let mut out = [0u8; 8];
    for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
        if chunk.len() != 2 {
            return None;
        }
        let hi = from_hex_digit(chunk[0])?;
        let lo = from_hex_digit(chunk[1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn bytes_to_hex_lower(bytes: &[u8]) -> alloc::string::String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = alloc::string::String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

/// Secure match: exact equality, or prefix-upgrade when `stored` is a
/// prefix-only placeholder for `candidate`. Never equates two full keys that
/// only share `[..8]`.
pub fn keys_match_secure(stored: &[u8; 32], candidate: &[u8; 32]) -> Option<KeyMatch> {
    if stored == candidate {
        return Some(KeyMatch::Exact);
    }
    if !pubkey_is_full(stored) && stored[..8] == candidate[..8] {
        return Some(KeyMatch::PrefixUpgrade);
    }
    None
}

/// Flash-ring / tombstone policy — same as [`keys_match_secure`] (two full keys
/// sharing only an 8-byte prefix are **not** the same contact).
pub fn keys_match_storage(a: &[u8; 32], b: &[u8; 32]) -> bool {
    keys_match_secure(a, b).is_some()
}

/// True for Discover fallback labels like `Node-AD412ECC` (no Advert name yet).
pub fn is_placeholder_node_name(name: &str) -> bool {
    let rest = match name.strip_prefix("Node-") {
        Some(r) if !r.is_empty() => r,
        _ => return false,
    };
    rest.len() <= 16 && rest.chars().all(|c| c.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_and_prefix_upgrade() {
        let full = [0xABu8; 32];
        let mut prefix_only = [0u8; 32];
        prefix_only[..8].copy_from_slice(&full[..8]);
        assert_eq!(keys_match_secure(&full, &full), Some(KeyMatch::Exact));
        assert_eq!(
            keys_match_secure(&prefix_only, &full),
            Some(KeyMatch::PrefixUpgrade)
        );
        let mut other_full = full;
        other_full[31] ^= 0x01;
        assert!(keys_match_secure(&full, &other_full).is_none());
        assert!(!keys_match_storage(&full, &other_full));
    }

    #[test]
    fn prefix_hex_round_trip() {
        let mut pk = [0u8; 32];
        pk[..8].copy_from_slice(&[0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]);
        let hex = pubkey_prefix_hex(&pk);
        assert_eq!(hex, "0123456789abcdef");
        assert_eq!(parse_pubkey_prefix_hex(&hex), Some(pubkey_prefix(&pk)));
    }

    #[test]
    fn node_id_matches_wrapping_abs() {
        let mut pk = [0u8; 32];
        pk[..4].copy_from_slice(&(-5i32).to_le_bytes());
        assert_eq!(node_id_from_pubkey(&pk), (-5i32).wrapping_abs());
    }

    #[test]
    fn placeholder_node_names() {
        assert!(is_placeholder_node_name("Node-AD412ECC"));
        assert!(is_placeholder_node_name("Node-ab"));
        assert!(!is_placeholder_node_name("Node-"));
        assert!(!is_placeholder_node_name("SummitR1"));
        assert!(!is_placeholder_node_name("Node-notahex!!"));
    }
}
