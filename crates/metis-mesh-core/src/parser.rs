use alloc::string::String;

/// Structured metadata extracted from an incoming MeshCore text payload.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedMessage {
    pub has_self_mention: bool,
    pub mention_pill: Option<String>,
    pub channel_tag: Option<String>,
    pub shared_contact_name: Option<String>,
    /// Channel name from a `meshcore://channel/<name>` invite link.
    pub shared_channel_name: Option<String>,
    /// Hex PSK from a `meshcore://channel/<name>/<hex-key>` invite link (private channels).
    pub shared_channel_secret: Option<String>,
    pub gps_coords: Option<(f64, f64)>,
}

/// Zero-regex, `no_std` smart parser run once on packet receive.
/// Extracts `@mentions`, `#channels`, `meshcore://contact/<name>` shares,
/// `meshcore://channel/<name>[/<hex-key>]` channel invites, and inline
/// `lat, lon` GPS coordinates.
pub fn parse_message(body: &str, local_node_name: &str) -> ParsedMessage {
    let mut result = ParsedMessage {
        has_self_mention: false,
        mention_pill: None,
        channel_tag: None,
        shared_contact_name: None,
        shared_channel_name: None,
        shared_channel_secret: None,
        gps_coords: None,
    };

    // 1. Check MeshCore bracketed mentions first: `@[Display Name]` (handles spaces & emojis).
    if let Some(start) = body.find("@[") {
        let after = &body[start + 2..];
        if let Some(end) = after.find(']') {
            let name = after[..end].trim();
            if !name.is_empty() {
                if name.eq_ignore_ascii_case(local_node_name) {
                    result.has_self_mention = true;
                }
                result.mention_pill = Some(alloc::format!("@{}", name));
            }
        }
    }

    let tokens: alloc::vec::Vec<&str> = body.split_whitespace().collect();
    for (i, raw_token) in tokens.iter().enumerate() {
        let token = raw_token.trim_matches(|c: char| matches!(c, ',' | '.' | '!' | '?' | ';' | ':' | '(' | ')'));
        if token.is_empty() {
            continue;
        }

        if let Some(rest) = token.strip_prefix('@') {
            if !rest.is_empty() && !rest.starts_with('[') && result.mention_pill.is_none() {
                // If an emoji-only token follows `@` (e.g. `@🌲 PineRidge`), include the next word too.
                let is_non_ascii_only = !rest.chars().any(|c| c.is_ascii_alphanumeric());
                let full_name = if is_non_ascii_only {
                    if let Some(next_raw) = tokens.get(i + 1) {
                        let next_tok = next_raw.trim_matches(|c: char| matches!(c, ',' | '.' | '!' | '?' | ';' | ':' | '(' | ')'));
                        if !next_tok.is_empty() {
                            alloc::format!("{} {}", rest, next_tok)
                        } else {
                            String::from(rest)
                        }
                    } else {
                        String::from(rest)
                    }
                } else {
                    String::from(rest)
                };
                if full_name.eq_ignore_ascii_case(local_node_name) {
                    result.has_self_mention = true;
                }
                result.mention_pill = Some(alloc::format!("@{}", full_name));
            }
        } else if let Some(rest) = token.strip_prefix('#') {
            if !rest.is_empty() && result.channel_tag.is_none() {
                result.channel_tag = Some(alloc::format!("#{}", rest));
            }
        } else if let Some(rest) = token.strip_prefix("meshcore://contact/") {
            if !rest.is_empty() && result.shared_contact_name.is_none() {
                let name = rest.split('?').next().unwrap_or(rest);
                if !name.is_empty() {
                    result.shared_contact_name = Some(name.replace('_', " "));
                }
            }
        } else if let Some(rest) = token.strip_prefix("meshcore://channel/") {
            // Invite link: `meshcore://channel/<name>` for hashtag channels, or
            // `meshcore://channel/<name>/<32-hex-psk>` for private channels. The key
            // is carried verbatim; it is validated when the recipient taps Join.
            if result.shared_channel_name.is_none() {
                let (name, key) = match rest.split_once('/') {
                    Some((n, k)) => (n, Some(k)),
                    None => (rest, None),
                };
                // Require at least one letter/digit so a bare "#" is not an invite.
                if name.chars().any(|c| c.is_alphanumeric()) {
                    result.shared_channel_name = Some(String::from(name));
                    result.shared_channel_secret =
                        key.filter(|k| !k.is_empty()).map(String::from);
                }
            }
        }
    }

    result.gps_coords = extract_gps_coords(body);
    result
}

/// Detects a `lat, lon` pair anywhere in `body` (e.g. `38.7521, -121.2880`).
fn extract_gps_coords(body: &str) -> Option<(f64, f64)> {
    let bytes = body.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b',' {
            continue;
        }
        let left = body[..idx].trim_end();
        let right = body[idx + 1..].trim_start();

        let lat_token = left
            .rsplit(|c: char| c.is_whitespace() || matches!(c, '(' | '[' | ':'))
            .next()
            .unwrap_or("");
        let lon_token = right
            .split(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | ';'))
            .next()
            .unwrap_or("");

        if let (Ok(lat), Ok(lon)) = (lat_token.parse::<f64>(), lon_token.parse::<f64>()) {
            if (-90.0..=90.0).contains(&lat)
                && (-180.0..=180.0).contains(&lon)
                && (lat_token.contains('.') || lon_token.contains('.'))
            {
                return Some((lat, lon));
            }
        }
    }
    None
}

/// Format coordinates compactly for the inline `[ 📍 lat, lon ]` button.
pub fn format_coords(lat: f64, lon: f64) -> String {
    alloc::format!("{:.4}, {:.4}", lat, lon)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mentions_channels_contacts_and_gps() {
        let p = parse_message(
            "Hey @Metis check #trailhead camp at 38.7521, -121.2880 meshcore://contact/Sierra_Repeater",
            "Metis",
        );
        assert!(p.has_self_mention);
        assert_eq!(p.mention_pill.as_deref(), Some("@Metis"));
        assert_eq!(p.channel_tag.as_deref(), Some("#trailhead"));
        assert_eq!(p.shared_contact_name.as_deref(), Some("Sierra Repeater"));
        assert_eq!(p.gps_coords, Some((38.7521, -121.2880)));
    }

    #[test]
    fn parses_channel_invite_links() {
        // Hashtag invite: name only, no key (the PSK derives from the name).
        let p = parse_message("join us meshcore://channel/#socal tonight", "Metis");
        assert_eq!(p.shared_channel_name.as_deref(), Some("#socal"));
        assert_eq!(p.shared_channel_secret, None);

        // Private invite: name plus 32-hex PSK; trailing sentence punctuation is trimmed.
        let p = parse_message(
            "meshcore://channel/OpsRoom/8b3387e9c5cdea6ac9e5edbaa115cd72.",
            "Metis",
        );
        assert_eq!(p.shared_channel_name.as_deref(), Some("OpsRoom"));
        assert_eq!(
            p.shared_channel_secret.as_deref(),
            Some("8b3387e9c5cdea6ac9e5edbaa115cd72")
        );

        // Empty invite payload is ignored.
        let p = parse_message("meshcore://channel/ meshcore://channel/#", "Metis");
        assert_eq!(p.shared_channel_name, None);
    }
}
