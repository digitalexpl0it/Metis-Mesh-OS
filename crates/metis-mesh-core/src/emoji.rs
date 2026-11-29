//! Splits chat text into plain text plus emoji codes so the UI can draw emoji as Twemoji
//! artwork. The T-Deck build does not ship a vector emoji font (it overflows flash), so only
//! the codepoints in [`ART_CODEPOINTS`] are shown. Other emoji are removed from the display text
//! so they do not leave blank gaps.
//!
//! The list must stay in sync with the `EmojiGlyph` component in
//! `crates/metis-mesh-ui/ui/components.slint` and the SVG files in
//! `crates/metis-mesh-ui/assets/emojis/` (file name = lowercase hex codepoint).

use alloc::string::String;
use alloc::vec::Vec;

/// Codepoints with bundled Twemoji artwork. Keep sorted by intent, not value.
pub const ART_CODEPOINTS: &[u32] = &[
    // Reactions and common one-tap replies
    0x1F44D, // thumbs up
    0x1F44E, // thumbs down
    0x2764,  // heart
    0x1F602, // joy
    0x1F525, // fire
    0x1F389, // party popper
    0x1F44B, // waving hand
    0x1F44F, // clapping
    0x1F64F, // folded hands
    0x1F4AF, // hundred points
    0x1F4AA, // flexed biceps
    0x1F60A, // smiling eyes
    0x1F600, // grinning
    0x1F604, // grinning, smiling eyes
    0x1F609, // winking
    0x1F60E, // sunglasses
    0x1F622, // crying
    0x1F62D, // loudly crying
    0x1F914, // thinking
    0x1F49A, // green heart
    0x1F499, // blue heart
    // Mesh / radio / field
    0x1F332, // evergreen tree
    0x26F0,  // mountain
    0x1F3D4, // snow-capped mountain
    0x1F30A, // water wave
    0x1F4E1, // satellite antenna
    0x1F50B, // battery
    0x1F4CD, // round pushpin
    0x1F198, // SOS button
    0x26A0,  // warning
    0x1F680, // rocket
    0x2705,  // check mark button
    0x1F6A8, // police car light
    0x2757,  // red exclamation
    0x2753,  // red question
    0x1F6F0, // satellite
    0x1F4A1, // light bulb
    0x1F5FA, // world map
    0x1F3AF, // direct hit
    0x1F4BB, // laptop
    0x1F4F1, // mobile phone
    0x1F4FB, // radio
    0x1F697, // car
    0x1F3E0, // house
    0x1F37A, // beer
    0x2615,  // hot beverage
    0x2600,  // sun
    0x1F319, // crescent moon
    0x26A1,  // high voltage
    0x2B50,  // star
];

/// Result of splitting one message body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmojiSplit {
    /// Display text with artwork emoji and unsupported emoji removed.
    pub text: String,
    /// Lowercase hex codepoints of artwork emoji in order, e.g. `"1f44d"`.
    pub codes: Vec<String>,
}

/// Maps typographic punctuation from iOS/Android keyboards (curly quotes, em-dashes, NBSP)
/// to ASCII equivalents so Slint's embedded bitmap font renders `I’m` as `I'm`, never `I  m`.
fn push_normalized_char(buf: &mut String, ch: char) {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{2032}' => buf.push('\''),
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{2033}' => buf.push('"'),
        '\u{2013}' | '\u{2014}' | '\u{2212}' => buf.push('-'),
        '\u{2026}' => buf.push_str("..."),
        '\u{00A0}' => buf.push(' '),
        other => buf.push(other),
    }
}

/// One inline run in an emoji-capable text field: either plain text (preserving exact spaces)
/// or an emoji lookup key (`Unicode scalar` or WADAMESH flag-pair key).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmojiRun {
    Text(String),
    Emoji(u32),
}

/// Splits `input` into ordered inline [`EmojiRun`]s preserving exact character and space
/// positions, e.g. `"hello 👋 how are you ❤️"` → `[Text("hello "), Emoji(0x1F44B), Text(" how are you "), Emoji(0x2764)]`.
pub fn split_emoji_runs(input: &str) -> Vec<EmojiRun> {
    let mut runs: Vec<EmojiRun> = Vec::new();
    let mut buf = String::new();
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        let cp = ch as u32;
        if is_emoji_modifier(cp) {
            continue;
        }
        if (crate::emoji_pack::RI_FIRST..=crate::emoji_pack::RI_LAST).contains(&cp) {
            if let Some(&next_ch) = chars.peek() {
                if let Some(fk) = crate::emoji_pack::flag_pair_key(cp, next_ch as u32) {
                    chars.next();
                    if !buf.is_empty() {
                        runs.push(EmojiRun::Text(core::mem::take(&mut buf)));
                    }
                    runs.push(EmojiRun::Emoji(fk));
                    continue;
                }
            }
        }
        if is_emoji_scalar(cp) {
            if !buf.is_empty() {
                runs.push(EmojiRun::Text(core::mem::take(&mut buf)));
            }
            runs.push(EmojiRun::Emoji(cp));
            continue;
        }
        push_normalized_char(&mut buf, ch);
    }
    if !buf.is_empty() {
        runs.push(EmojiRun::Text(buf));
    }
    runs
}

/// Result of splitting one message body into plain text plus raw emoji lookup keys
/// (Unicode codepoints or WADAMESH flag-pair keys `0xF0000 + ...`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmojiKeySplit {
    /// Display text with emoji scalars removed.
    pub text: String,
    /// Lookup keys in display order (matches `EmojiPack::decode_rgba8` and built-in table).
    pub keys: Vec<u32>,
}

/// Splits `input` into plain display text and emoji lookup keys (including regional-indicator
/// country flags and all standard Unicode emoji blocks, not limited to a tiny built-in list).
pub fn split_emoji_keys(input: &str) -> EmojiKeySplit {
    let mut text = String::with_capacity(input.len());
    let mut keys: Vec<u32> = Vec::new();
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        let cp = ch as u32;
        if is_emoji_modifier(cp) {
            continue;
        }
        // Regional-indicator country flag pairs (e.g. 🇺🇸 = U+1F1FA U+1F1F8)
        if (crate::emoji_pack::RI_FIRST..=crate::emoji_pack::RI_LAST).contains(&cp) {
            if let Some(&next_ch) = chars.peek() {
                if let Some(fk) = crate::emoji_pack::flag_pair_key(cp, next_ch as u32) {
                    chars.next();
                    keys.push(fk);
                    continue;
                }
            }
        }
        if is_emoji_scalar(cp) {
            keys.push(cp);
            continue;
        }
        if ch == ' ' && (text.is_empty() || text.ends_with(' ')) {
            continue;
        }
        push_normalized_char(&mut text, ch);
    }

    EmojiKeySplit {
        text: text.trim().into(),
        keys,
    }
}

/// Returns `true` for codepoints that Slint would draw as emoji.
fn is_emoji_scalar(cp: u32) -> bool {
    matches!(
        cp,
        0x1F1E6..=0x1FAFF
            | 0x2600..=0x27BF
            | 0x2300..=0x23FF
            | 0x2B05..=0x2B55
            | 0x00A9
            | 0x00AE
            | 0x203C
            | 0x2049
            | 0x2122
            | 0x2139
            | 0x2194..=0x21AA
            | 0x2934..=0x2935
            | 0x3030
            | 0x303D
            | 0x3297
            | 0x3299
    )
}

/// Modifiers that attach to an emoji (variation selectors, ZWJ, skin tones) and never render alone.
fn is_emoji_modifier(cp: u32) -> bool {
    matches!(cp, 0xFE0E | 0xFE0F | 0x200D | 0x1F3FB..=0x1F3FF | 0x20E3)
}

/// Split `input` into display text and artwork emoji codes.
pub fn split_emoji(input: &str) -> EmojiSplit {
    let mut text = String::with_capacity(input.len());
    let mut codes: Vec<String> = Vec::new();

    for ch in input.chars() {
        let cp = ch as u32;
        if is_emoji_modifier(cp) {
            continue;
        }
        if is_emoji_scalar(cp) {
            if ART_CODEPOINTS.contains(&cp) {
                codes.push(hex_lower(cp));
            }
            continue;
        }
        // Collapse runs of spaces left behind by removed emoji.
        if ch == ' ' && (text.is_empty() || text.ends_with(' ')) {
            continue;
        }
        text.push(ch);
    }

    let trimmed = text.trim().into();
    EmojiSplit {
        text: trimmed,
        codes,
    }
}

fn hex_lower(cp: u32) -> String {
    let mut out = String::with_capacity(6);
    let mut started = false;
    for shift in (0..8).rev() {
        let nibble = ((cp >> (shift * 4)) & 0xF) as u8;
        if nibble != 0 || started || shift == 0 {
            started = true;
            out.push(match nibble {
                0..=9 => (b'0' + nibble) as char,
                _ => (b'a' + nibble - 10) as char,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_artwork_emoji_out_of_text() {
        let s = split_emoji("hi 👍 there");
        assert_eq!(s.text, "hi there");
        assert_eq!(s.codes, alloc::vec![String::from("1f44d")]);
    }

    #[test]
    fn handles_variation_selectors_and_repeats() {
        let s = split_emoji("❤️🔥🔥");
        assert_eq!(s.text, "");
        assert_eq!(
            s.codes,
            alloc::vec![String::from("2764"), String::from("1f525"), String::from("1f525")]
        );
    }

    #[test]
    fn unsupported_emoji_are_dropped_from_text() {
        let s = split_emoji("unknown 🦄 ok");
        assert_eq!(s.text, "unknown ok");
        assert!(s.codes.is_empty());
    }

    #[test]
    fn plain_text_is_untouched() {
        let s = split_emoji("  Hello MeshCore  ");
        assert_eq!(s.text, "Hello MeshCore");
        assert!(s.codes.is_empty());
    }

    #[test]
    fn hex_has_no_leading_zeros() {
        assert_eq!(hex_lower(0x2764), "2764");
        assert_eq!(hex_lower(0x1F44D), "1f44d");
        assert_eq!(hex_lower(0x2600), "2600");
    }
}
