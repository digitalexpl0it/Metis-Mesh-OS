use alloc::string::{String, ToString};

/// Fixed 8-color high-contrast dark-UI accent palette for `node_id % 8`.
/// Packed as `0xRRGGBB` so it converts cleanly into Slint `Color` or `Rgb565`.
pub const AVATAR_PALETTE: [u32; 8] = [
    0x38BDF8, // Cyan-Blue
    0xA78BFA, // Violet
    0x34D399, // Emerald
    0xFB7185, // Rose
    0xFBBF24, // Amber
    0x2DD4BF, // Teal
    0xF97316, // Orange
    0x818CF8, // Indigo
];

/// Deterministic RGB accent color for a given MeshCore node ID.
#[inline]
pub const fn accent_rgb(node_id: u32) -> u32 {
    AVATAR_PALETTE[(node_id as usize) & 7]
}

/// Deterministic RGB accent color hashed from a sender/channel name so every user
/// gets a distinct, consistent avatar and bubble accent color.
pub fn accent_rgb_for_name(name: &str) -> u32 {
    let mut h: u32 = 2166136261;
    for b in name.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(16777619);
    }
    accent_rgb(h)
}

/// Extract the first emoji-like codepoint (or fallback first uppercase ASCII letter)
/// from a sender/node display name. Pure `no_std`, zero regex overhead.
pub fn avatar_glyph(name: &str) -> String {
    for ch in name.chars() {
        if is_emoji_scalar(ch) {
            return ch.to_string();
        }
    }

    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            return ch.to_ascii_uppercase().to_string();
        }
    }

    String::from("?")
}

/// Strips a leading emoji decoration (and following spaces) so list labels stay
/// readable when the emoji font is missing (WASM) while [`avatar_glyph`] still
/// fills the avatar badge. Falls back to the original string if nothing remains.
pub fn display_label(name: &str) -> String {
    let mut started = false;
    let mut out = String::new();
    for ch in name.chars() {
        if !started {
            // Skip emoji scalars, variation selectors, ZWJ, and whitespace.
            if is_emoji_scalar(ch) || matches!(ch, '\u{fe0e}' | '\u{fe0f}' | '\u{200d}') || ch.is_whitespace()
            {
                continue;
            }
            started = true;
        }
        out.push(ch);
    }
    if out.is_empty() {
        String::from(name)
    } else {
        out
    }
}

#[inline]
fn is_emoji_scalar(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x1F300..=0x1FAFF | 0x2600..=0x27BF | 0x2300..=0x23FF
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_emoji_or_uppercase_initial() {
        assert_eq!(avatar_glyph("🏔️ SierraBase"), "🏔");
        assert_eq!(avatar_glyph("alice_node"), "A");
        assert_eq!(avatar_glyph("   "), "?");
    }

    #[test]
    fn display_label_drops_leading_emoji() {
        assert_eq!(display_label("🌲 PineRidge"), "PineRidge");
        assert_eq!(display_label("⚡ AlexK"), "AlexK");
        assert_eq!(display_label("#Public"), "#Public");
        assert_eq!(display_label("alice"), "alice");
    }

    #[test]
    fn palette_is_deterministic() {
        assert_eq!(accent_rgb(0), AVATAR_PALETTE[0]);
        assert_eq!(accent_rgb(8), AVATAR_PALETTE[0]);
        assert_eq!(accent_rgb(13), AVATAR_PALETTE[5]);
    }
}
