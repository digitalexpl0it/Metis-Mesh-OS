use alloc::string::String;

/// Structured metadata extracted from an incoming MeshCore text payload.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedMessage {
    pub has_self_mention: bool,
    pub mention_pill: Option<String>,
    pub channel_tag: Option<String>,
    pub shared_contact_name: Option<String>,
    /// Node public key (64 hex chars) shared via `meshcore://contact/<key>`,
    /// a bare key, or a `<key>` paste. Takes priority over a name-only share
    /// when saving, because name-derived keys do not identify a real node.
    pub shared_contact_pubkey: Option<String>,
    /// Channel name from a `meshcore://channel/<name>` invite link.
    pub shared_channel_name: Option<String>,
    /// Hex PSK from a `meshcore://channel/<name>/<hex-key>` invite link (private channels).
    pub shared_channel_secret: Option<String>,
    pub gps_coords: Option<(f64, f64)>,
}

/// Zero-regex, `no_std` smart parser run once on packet receive.
/// Extracts `@mentions`, `#channels`, `meshcore://contact/<name>` shares,
/// shared node public keys (`meshcore://contact/<64-hex>`, the official
/// `meshcore://contact/add?name=…&public_key=…&type=…` share link, bare or
/// `<…>`-wrapped 64-hex), `meshcore://channel/<name>[/<hex-key>]` channel
/// invites (plus the official `…/channel/add?name=…&secret=…` form), and
/// inline `lat, lon` GPS coordinates.
pub fn parse_message(body: &str, local_node_name: &str) -> ParsedMessage {
    let mut result = ParsedMessage {
        has_self_mention: false,
        mention_pill: None,
        channel_tag: None,
        shared_contact_name: None,
        shared_contact_pubkey: None,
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
            if !rest.is_empty() {
                // Two shapes: ours/legacy `meshcore://contact/<name|key>[?…]`
                // and the official MeshCore / WadaMesh share link
                // `meshcore://contact/add?name=<name>&public_key=<key>&type=<n>`.
                let (path, query) = match rest.split_once('?') {
                    Some((p, q)) => (p, Some(q)),
                    None => (rest, None),
                };
                if path != "add" && !path.is_empty() {
                    if is_pubkey_hex(path) {
                        // `meshcore://contact/<64-hex>`: a real key share. Do
                        // not also record it as a "name" — saving would derive
                        // a bogus key from the hex text instead of using the
                        // key itself.
                        if result.shared_contact_pubkey.is_none() {
                            result.shared_contact_pubkey = Some(String::from(path));
                        }
                    } else if result.shared_contact_name.is_none() {
                        result.shared_contact_name = Some(decode_share_name(path));
                    }
                }
                if let Some(query) = query {
                    let q = share_query(query);
                    if result.shared_contact_pubkey.is_none() {
                        if let Some(k) = q.public_key.filter(|k| is_pubkey_hex(k)) {
                            result.shared_contact_pubkey = Some(String::from(k));
                        }
                    }
                    if result.shared_contact_name.is_none() {
                        if let Some(n) = q.name {
                            result.shared_contact_name = Some(decode_share_name(n));
                        }
                    }
                }
            }
        } else if let Some(rest) = token.strip_prefix("meshcore://channel/") {
            // Invite link: `meshcore://channel/<name>` for hashtag channels, or
            // `meshcore://channel/<name>/<32-hex-psk>` for private channels. The key
            // is carried verbatim; it is validated when the recipient taps Join.
            // The official share form `meshcore://channel/add?name=<n>&secret=<hex>`
            // is read from its query instead.
            if result.shared_channel_name.is_none() {
                let (path, query) = match rest.split_once('?') {
                    Some((p, q)) => (p, Some(q)),
                    None => (rest, None),
                };
                if path == "add" {
                    if let Some(query) = query {
                        let q = share_query(query);
                        if let Some(n) = q
                            .name
                            .filter(|n| n.chars().any(|c| c.is_alphanumeric()))
                        {
                            result.shared_channel_name = Some(decode_share_name(n));
                        }
                        // Only 32-hex secrets ride along; base64 / short /
                        // non-hex secrets from other apps are dropped.
                        if let Some(s) = q.secret.filter(|s| is_channel_psk_hex(s)) {
                            result.shared_channel_secret = Some(String::from(s));
                        }
                    }
                } else {
                    let (name, key) = match path.split_once('/') {
                        Some((n, k)) => (n, Some(k)),
                        None => (path, None),
                    };
                    // Require at least one letter/digit so a bare "#" is not an invite.
                    if name.chars().any(|c| c.is_alphanumeric()) {
                        result.shared_channel_name = Some(String::from(name));
                        // Path-form PSK must match query-form: exactly 32 hex.
                        result.shared_channel_secret =
                            key.filter(|k| is_channel_psk_hex(k)).map(String::from);
                    }
                }
            }
        } else if result.shared_contact_pubkey.is_none() {
            // Bare public key share: people paste keys as `8b33…` or `<8b33…>`,
            // not always as a `meshcore://` URL.
            if let Some(key) = extract_bare_pubkey(token) {
                result.shared_contact_pubkey = Some(key);
            }
        }
    }

    result.gps_coords = extract_gps_coords(body);
    result
}

/// A MeshCore node public key is 32 bytes rendered as exactly 64 hex chars.
/// Requiring exactly 64 keeps 32-hex channel PSKs (and SHA fragments) from
/// being mistaken for contact keys.
fn is_pubkey_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Private-channel PSK share: exactly 16 bytes as 32 ASCII hex digits.
/// Path-form and query-form invites both use this so join never sees a
/// half-parsed or base64 secret from the parser.
fn is_channel_psk_hex(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Decodes a name carried by a share link: `%20` and legacy `_` separators.
/// Hand-rolled (no `str::replace`) to keep both generic pattern
/// instantiations out of the firmware image.
fn decode_share_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'_' {
            out.push(' ');
            i += 1;
        } else if bytes[i] == b'%'
            && bytes.get(i + 1) == Some(&b'2')
            && bytes.get(i + 2) == Some(&b'0')
        {
            out.push(' ');
            i += 3;
        } else {
            let c = raw[i..].chars().next().unwrap_or('\u{fffd}');
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

/// The interesting params of a `meshcore://…/add?…` share link (the official
/// MeshCore / WadaMesh form: `…/add?name=N&public_key=K&type=T`). Unknown
/// params (`type=`, future extensions) are ignored.
struct ShareQuery<'a> {
    name: Option<&'a str>,
    public_key: Option<&'a str>,
    secret: Option<&'a str>,
}

fn share_query(query: &str) -> ShareQuery<'_> {
    let mut out = ShareQuery {
        name: None,
        public_key: None,
        secret: None,
    };
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        match key {
            "name" => out.name = Some(value),
            "public_key" | "key" => out.public_key = Some(value),
            "secret" => out.secret = Some(value),
            _ => {}
        }
    }
    out
}

/// Finds a shared node key in a non-URL token: either the whole token after
/// unwrapping paste brackets (`<…>`, `"…"`, `[...]`, backticks), or one
/// maximal exactly-64-hex run inside wrapper text (`pubkey=<hex>`, a scheme-
/// less pasted URL, `<hex> (name)`, …). Longer hex blobs never match, so full
/// contact-card dumps and over-long hashes stay inert.
fn extract_bare_pubkey(token: &str) -> Option<String> {
    let cand = token.trim_matches(|c: char| {
        matches!(c, '<' | '>' | '[' | ']' | '"' | '\'' | '`')
    });
    if is_pubkey_hex(cand) {
        return Some(String::from(cand));
    }
    let bytes = token.as_bytes();
    let mut run_start: Option<usize> = None;
    for i in 0..=bytes.len() {
        let in_run = i < bytes.len() && bytes[i].is_ascii_hexdigit();
        match (run_start, in_run) {
            (None, true) => run_start = Some(i),
            (Some(start), false) => {
                if i - start == 64 {
                    return Some(String::from(&token[start..i]));
                }
                run_start = None;
            }
            _ => {}
        }
    }
    None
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

/// Removes `meshcore://contact/…` and `meshcore://channel/…` tokens from a
/// message body so the bubble can show the human text while the Add/Join chip
/// carries the share metadata (from [`parse_message`]).
pub fn strip_share_links(body: &str) -> String {
    let mut out = String::new();
    for raw in body.split_whitespace() {
        let token = raw.trim_matches(|c: char| {
            matches!(c, ',' | '.' | '!' | '?' | ';' | ':' | '(' | ')' | '<' | '>')
        });
        if token.starts_with("meshcore://contact/") || token.starts_with("meshcore://channel/")
        {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(raw);
    }
    out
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
    fn strips_share_links_from_display_body() {
        let body = "My contact card: meshcore://contact/add?name=Pine_Ridge&public_key=7c1d9e02a4b84f6c8d0e3a5b7c9d1f207c1d9e02a4b84f6c8d0e3a5b7c9d1f20&type=1";
        assert_eq!(strip_share_links(body), "My contact card:");
        assert_eq!(
            strip_share_links("join meshcore://channel/#WeekendNet tonight"),
            "join tonight"
        );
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

        // Path-form non-hex / wrong-length secrets are dropped (name still joins).
        let p = parse_message("meshcore://channel/OpsRoom/not-a-hex-secret!!", "Metis");
        assert_eq!(p.shared_channel_name.as_deref(), Some("OpsRoom"));
        assert_eq!(p.shared_channel_secret, None);
        let p = parse_message("meshcore://channel/OpsRoom/abcd", "Metis");
        assert_eq!(p.shared_channel_name.as_deref(), Some("OpsRoom"));
        assert_eq!(p.shared_channel_secret, None);
    }

    #[test]
    fn parses_shared_contact_pubkeys() {
        const KEY: &str =
            "8b3387e9c5cdea6ac9e5edbaa115cd728b3387e9c5cdea6ac9e5edbaa115cd72";

        // Bare key pasted into a sentence.
        let p = parse_message(&alloc::format!("add me: {KEY}"), "Metis");
        assert_eq!(p.shared_contact_pubkey.as_deref(), Some(KEY));
        assert_eq!(p.shared_contact_name, None);

        // Angle-bracketed key with trailing sentence punctuation.
        let p = parse_message(&alloc::format!("my key <{KEY}>."), "Metis");
        assert_eq!(p.shared_contact_pubkey.as_deref(), Some(KEY));

        // Uppercase keys are accepted verbatim.
        let upper = KEY.to_uppercase();
        let p = parse_message(&alloc::format!("key is {upper}"), "Metis");
        assert_eq!(p.shared_contact_pubkey.as_deref(), Some(upper.as_str()));

        // Key carried by the contact URL form: key wins, no fake "name".
        let p = parse_message(&alloc::format!("meshcore://contact/{KEY}"), "Metis");
        assert_eq!(p.shared_contact_pubkey.as_deref(), Some(KEY));
        assert_eq!(p.shared_contact_name, None);

        // Name URL still resolves as a name only.
        let p = parse_message("add meshcore://contact/Sierra_Repeater pls", "Metis");
        assert_eq!(p.shared_contact_name.as_deref(), Some("Sierra Repeater"));
        assert_eq!(p.shared_contact_pubkey, None);

        // A 32-hex channel PSK is never a contact key, in or out of a URL.
        let p = parse_message(
            "meshcore://channel/OpsRoom/8b3387e9c5cdea6ac9e5edbaa115cd72",
            "Metis",
        );
        assert_eq!(p.shared_contact_pubkey, None);
        let p = parse_message("psk 8b3387e9c5cdea6ac9e5edbaa115cd72 here", "Metis");
        assert_eq!(p.shared_contact_pubkey, None);
    }

    #[test]
    fn parses_official_share_links_and_wrapped_keys() {
        const KEY: &str =
            "8b3387e9c5cdea6ac9e5edbaa115cd728b3387e9c5cdea6ac9e5edbaa115cd72";

        // The official MeshCore / WadaMesh share link (QR format pasted as
        // text): name AND real key, `type=` ignored. This used to parse as a
        // contact literally named "add" with a bogus derived key.
        let p = parse_message(
            &alloc::format!(
                "meshcore://contact/add?name=Sierra_Repeater&public_key={KEY}&type=2"
            ),
            "Metis",
        );
        assert_eq!(p.shared_contact_name.as_deref(), Some("Sierra Repeater"));
        assert_eq!(p.shared_contact_pubkey.as_deref(), Some(KEY));

        // Params in another order, %20-encoded name.
        let p = parse_message(
            &alloc::format!("meshcore://contact/add?type=1&public_key={KEY}&name=John%20Doe"),
            "Metis",
        );
        assert_eq!(p.shared_contact_name.as_deref(), Some("John Doe"));
        assert_eq!(p.shared_contact_pubkey.as_deref(), Some(KEY));

        // `key=` alias with no name; and the legacy name form gaining a key
        // from its query.
        let p = parse_message(&alloc::format!("meshcore://contact/add?key={KEY}"), "Metis");
        assert_eq!(p.shared_contact_pubkey.as_deref(), Some(KEY));
        assert_eq!(p.shared_contact_name, None);
        let p = parse_message(
            &alloc::format!("meshcore://contact/Sierra_Repeater?public_key={KEY}"),
            "Metis",
        );
        assert_eq!(p.shared_contact_name.as_deref(), Some("Sierra Repeater"));
        assert_eq!(p.shared_contact_pubkey.as_deref(), Some(KEY));

        // Angle-bracket-wrapped share URL: the key run is still recovered.
        let p = parse_message(
            &alloc::format!("<meshcore://contact/add?name=Ridge&public_key={KEY}&type=2>"),
            "Metis",
        );
        assert_eq!(p.shared_contact_pubkey.as_deref(), Some(KEY));

        // Labelled / wrapped bare keys.
        let p = parse_message(&alloc::format!("pubkey={KEY}"), "Metis");
        assert_eq!(p.shared_contact_pubkey.as_deref(), Some(KEY));
        let p = parse_message(&alloc::format!("<<{KEY}>>"), "Metis");
        assert_eq!(p.shared_contact_pubkey.as_deref(), Some(KEY));

        // A 128-hex contact-card blob is not a key (no half-matches).
        let p = parse_message(&alloc::format!("card {KEY}{KEY}"), "Metis");
        assert_eq!(p.shared_contact_pubkey, None);

        // The official channel share form: name + hex secret.
        let p = parse_message(
            "meshcore://channel/add?name=OpsRoom&secret=8b3387e9c5cdea6ac9e5edbaa115cd72",
            "Metis",
        );
        assert_eq!(p.shared_channel_name.as_deref(), Some("OpsRoom"));
        assert_eq!(
            p.shared_channel_secret.as_deref(),
            Some("8b3387e9c5cdea6ac9e5edbaa115cd72")
        );

        // A base64 secret is dropped (hashtag join), never half-parsed.
        let p = parse_message(
            "meshcore://channel/add?name=socal&secret=izOH6cXN6mrJ5e26oRXNcg==",
            "Metis",
        );
        assert_eq!(p.shared_channel_name.as_deref(), Some("socal"));
        assert_eq!(p.shared_channel_secret, None);
    }
}
