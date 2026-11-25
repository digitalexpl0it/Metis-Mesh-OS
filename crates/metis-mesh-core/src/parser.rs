use alloc::string::String;

/// Structured metadata extracted from an incoming MeshCore text payload.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedMessage {
    pub has_self_mention: bool,
    pub mention_pill: Option<String>,
    pub channel_tag: Option<String>,
    pub shared_contact_name: Option<String>,
    pub gps_coords: Option<(f64, f64)>,
}

/// Zero-regex, `no_std` smart parser run once on packet receive.
/// Extracts `@mentions`, `#channels`, `meshcore://contact/<name>` shares,
/// and inline `lat, lon` GPS coordinates.
pub fn parse_message(body: &str, local_node_name: &str) -> ParsedMessage {
    let mut result = ParsedMessage {
        has_self_mention: false,
        mention_pill: None,
        channel_tag: None,
        shared_contact_name: None,
        gps_coords: None,
    };

    for raw_token in body.split_whitespace() {
        let token = raw_token.trim_matches(|c: char| matches!(c, ',' | '.' | '!' | '?' | ';' | ':' | '(' | ')'));
        if token.is_empty() {
            continue;
        }

        if let Some(rest) = token.strip_prefix('@') {
            if !rest.is_empty() && result.mention_pill.is_none() {
                let pill = alloc::format!("@{}", rest);
                if rest.eq_ignore_ascii_case(local_node_name) {
                    result.has_self_mention = true;
                }
                result.mention_pill = Some(pill);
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
}
