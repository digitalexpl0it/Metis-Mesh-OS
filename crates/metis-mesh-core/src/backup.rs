//! Encrypted backup format (`MMBK`, version 1).
//!
//! ```text
//! magic "MMBK" | version u8 | kdf u8 | iterations u32 LE | salt[16] | nonce[12] | ct_len u32 LE
//! | ciphertext[ct_len] (includes the 16-byte Poly1305 tag)
//! ```
//!
//! * Key: PBKDF2-HMAC-SHA256(passphrase, salt, iterations) -> 32 bytes. The iteration count
//!   is stored in the header, so it can be raised later without a format change.
//! * Cipher: ChaCha20-Poly1305 with the 42-byte header as associated data. Any change to the
//!   header (including the KDF parameters) fails authentication.
//! * Salt and nonce come from the caller. The device uses its hardware RNG (see the
//!   firmware `backup` module), so this crate stays deterministic for tests.
//!
//! Plaintext is a *bundle*: a sequence of `tag u8 | len u32 LE | data` sections. Unknown tags
//! are preserved by the decoder so an older image can carry newer sections through a restore.

use alloc::string::String;
use alloc::vec::Vec;

use crate::settings::{Settings, SettingsError};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use sha2::Sha256;

pub const BACKUP_MAGIC: [u8; 4] = *b"MMBK";
pub const BACKUP_VERSION: u8 = 1;
pub const KDF_PBKDF2_SHA256: u8 = 1;

pub const SALT_LEN: usize = 16;
pub const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const HEADER_LEN: usize = 4 + 1 + 1 + 4 + SALT_LEN + NONCE_LEN + 4;

/// Shortest passphrase accepted for export.
pub const MIN_PASSPHRASE_LEN: usize = 8;
/// Iterations used for new backups. Tune on hardware (see the hardware checklist).
pub const DEFAULT_ITERATIONS: u32 = 120_000;
/// Upper bound accepted on import. Stops a crafted file from pinning the CPU for minutes.
pub const MAX_ITERATIONS: u32 = 1_000_000;

/// Section tag: device settings (`settings::Settings::encode` output).
pub const SECTION_SETTINGS: u8 = 1;

/// Backup files are `BKPnnnnn.MBK` in the card's `BACKUPS` directory.
pub const BACKUP_NAME_PREFIX: &str = "BKP";
pub const BACKUP_NAME_EXT: &str = "MBK";
/// Largest number the five-digit name field can hold.
pub const MAX_BACKUP_INDEX: u32 = 99_999;
/// Largest backup file the device will read back. Real backups are a few hundred bytes;
/// the cap stops a damaged or hostile file from exhausting RAM.
pub const MAX_BACKUP_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupError {
    PassphraseTooShort,
    Truncated,
    BadMagic,
    UnsupportedVersion(u8),
    UnsupportedKdf(u8),
    IterationsOutOfRange(u32),
    /// Wrong passphrase, or the file was modified. The two cannot be told apart by design.
    AuthFailed,
    BadBundle,
    /// The bundle has no settings section.
    MissingSettings,
    /// The settings section is damaged (bad magic or CRC).
    BadSettings,
    /// The settings section was written by a newer image. Refused, not guessed at.
    NewerSettings(u8),
}

/// File name for backup number `index`, in 8.3 form so it fits FAT (`BKP00001.MBK`).
/// Returns `None` when the index does not fit the five-digit field.
pub fn backup_file_name(index: u32) -> Option<String> {
    if index == 0 || index > MAX_BACKUP_INDEX {
        return None;
    }
    Some(alloc::format!("{BACKUP_NAME_PREFIX}{index:05}.{BACKUP_NAME_EXT}"))
}

/// Highest backup number in use, or 0 when there are none. FAT returns names in directory
/// order, so the scan takes the maximum rather than the last entry.
pub fn highest_backup_index<'a>(names: impl IntoIterator<Item = &'a str>) -> u32 {
    names
        .into_iter()
        .filter_map(parse_backup_index)
        .max()
        .unwrap_or(0)
}

/// Parses `BKPnnnnn.MBK` (case-insensitive) into its number. Anything else is `None`.
pub fn parse_backup_index(name: &str) -> Option<u32> {
    let upper = name.to_ascii_uppercase();
    let digits = upper
        .strip_prefix(BACKUP_NAME_PREFIX)?
        .strip_suffix(&alloc::format!(".{BACKUP_NAME_EXT}"))?;
    if digits.len() != 5 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let index: u32 = digits.parse().ok()?;
    (index >= 1).then_some(index)
}

/// Encrypts the device settings into a backup file.
pub fn export_settings(
    passphrase: &[u8],
    settings: &Settings,
    iterations: u32,
    salt: &[u8; SALT_LEN],
    nonce: &[u8; NONCE_LEN],
) -> Result<Vec<u8>, BackupError> {
    let body = settings.encode();
    let bundle = encode_bundle(&[(SECTION_SETTINGS, &body)]);
    seal(passphrase, &bundle, iterations, salt, nonce)
}

/// Decrypts a backup file and returns the settings it carries. Other sections are ignored
/// here, so a newer image can add sections without breaking an older restore.
pub fn import_settings(passphrase: &[u8], blob: &[u8]) -> Result<Settings, BackupError> {
    let plain = open(passphrase, blob)?;
    let sections = decode_bundle(&plain)?;
    let body = find_section(&sections, SECTION_SETTINGS).ok_or(BackupError::MissingSettings)?;
    Settings::decode(body).map_err(|e| match e {
        SettingsError::TooNew(v) => BackupError::NewerSettings(v),
        _ => BackupError::BadSettings,
    })
}

/// Encrypts `plaintext` under `passphrase`.
pub fn seal(
    passphrase: &[u8],
    plaintext: &[u8],
    iterations: u32,
    salt: &[u8; SALT_LEN],
    nonce: &[u8; NONCE_LEN],
) -> Result<Vec<u8>, BackupError> {
    if passphrase.len() < MIN_PASSPHRASE_LEN {
        return Err(BackupError::PassphraseTooShort);
    }
    if iterations == 0 || iterations > MAX_ITERATIONS {
        return Err(BackupError::IterationsOutOfRange(iterations));
    }

    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(&BACKUP_MAGIC);
    header.push(BACKUP_VERSION);
    header.push(KDF_PBKDF2_SHA256);
    header.extend_from_slice(&iterations.to_le_bytes());
    header.extend_from_slice(salt);
    header.extend_from_slice(nonce);
    let ct_len = plaintext.len() + TAG_LEN;
    header.extend_from_slice(&(ct_len as u32).to_le_bytes());

    let mut key = derive_key(passphrase, salt, iterations);
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
    let ciphertext = cipher.encrypt(
        Nonce::from_slice(nonce),
        Payload {
            msg: plaintext,
            aad: &header,
        },
    );
    wipe(&mut key);

    let ciphertext = ciphertext.map_err(|_| BackupError::AuthFailed)?;
    let mut out = header;
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Decrypts a backup. Returns the plaintext bundle bytes.
pub fn open(passphrase: &[u8], blob: &[u8]) -> Result<Vec<u8>, BackupError> {
    if blob.len() < HEADER_LEN {
        return Err(BackupError::Truncated);
    }
    if blob[..4] != BACKUP_MAGIC {
        return Err(BackupError::BadMagic);
    }
    if blob[4] != BACKUP_VERSION {
        return Err(BackupError::UnsupportedVersion(blob[4]));
    }
    if blob[5] != KDF_PBKDF2_SHA256 {
        return Err(BackupError::UnsupportedKdf(blob[5]));
    }
    let iterations = u32::from_le_bytes([blob[6], blob[7], blob[8], blob[9]]);
    if iterations == 0 || iterations > MAX_ITERATIONS {
        return Err(BackupError::IterationsOutOfRange(iterations));
    }
    let salt_start = 10;
    let nonce_start = salt_start + SALT_LEN;
    let len_start = nonce_start + NONCE_LEN;
    let salt: [u8; SALT_LEN] = blob[salt_start..nonce_start]
        .try_into()
        .map_err(|_| BackupError::Truncated)?;
    let nonce: [u8; NONCE_LEN] = blob[nonce_start..len_start]
        .try_into()
        .map_err(|_| BackupError::Truncated)?;
    let ct_len = u32::from_le_bytes([
        blob[len_start],
        blob[len_start + 1],
        blob[len_start + 2],
        blob[len_start + 3],
    ]) as usize;
    if blob.len() != HEADER_LEN + ct_len || ct_len < TAG_LEN {
        return Err(BackupError::Truncated);
    }

    if passphrase.is_empty() {
        return Err(BackupError::AuthFailed);
    }
    let header = &blob[..HEADER_LEN];
    let mut key = derive_key(passphrase, &salt, iterations);
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
    let plaintext = cipher.decrypt(
        Nonce::from_slice(&nonce),
        Payload {
            msg: &blob[HEADER_LEN..],
            aad: header,
        },
    );
    wipe(&mut key);
    plaintext.map_err(|_| BackupError::AuthFailed)
}

fn derive_key(passphrase: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut key = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(passphrase, salt, iterations, &mut key);
    key
}

/// Overwrites `buf` with zeros in a way the optimiser is not allowed to drop.
fn wipe(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, exclusive reference to a `u8`.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
}

/// Zeroes and empties a passphrase buffer. Used once an entry has been consumed or cancelled.
pub fn wipe_string(s: &mut String) {
    // SAFETY: zero bytes are valid UTF-8, and the string is cleared straight after, so the
    // `String` invariant is never observed in a broken state.
    let bytes = unsafe { s.as_bytes_mut() };
    wipe(bytes);
    s.clear();
}

/// Serialises `(tag, data)` sections into a bundle.
pub fn encode_bundle(sections: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (tag, data) in sections {
        out.push(*tag);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
    }
    out
}

/// Parses a bundle. Sections keep their order, and unknown tags are returned unchanged.
pub fn decode_bundle(bytes: &[u8]) -> Result<Vec<(u8, Vec<u8>)>, BackupError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        if pos + 5 > bytes.len() {
            return Err(BackupError::BadBundle);
        }
        let tag = bytes[pos];
        let len = u32::from_le_bytes([bytes[pos + 1], bytes[pos + 2], bytes[pos + 3], bytes[pos + 4]])
            as usize;
        pos += 5;
        let end = pos.checked_add(len).ok_or(BackupError::BadBundle)?;
        if end > bytes.len() {
            return Err(BackupError::BadBundle);
        }
        out.push((tag, bytes[pos..end].to_vec()));
        pos = end;
    }
    Ok(out)
}

/// Finds the first section with `tag`.
pub fn find_section(sections: &[(u8, Vec<u8>)], tag: u8) -> Option<&[u8]> {
    sections
        .iter()
        .find(|(t, _)| *t == tag)
        .map(|(_, data)| data.as_slice())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const SALT: [u8; SALT_LEN] = [7; SALT_LEN];
    const NONCE: [u8; NONCE_LEN] = [9; NONCE_LEN];
    /// Low cost so the tests stay fast. The device uses DEFAULT_ITERATIONS.
    const FAST: u32 = 1_000;

    fn sealed(plain: &[u8]) -> Vec<u8> {
        seal(b"correct horse", plain, FAST, &SALT, &NONCE).unwrap()
    }

    #[test]
    fn round_trip_recovers_plaintext() {
        let plain = b"settings bytes".to_vec();
        let blob = sealed(&plain);
        assert_eq!(open(b"correct horse", &blob).unwrap(), plain);
    }

    #[test]
    fn wrong_passphrase_fails_authentication() {
        let blob = sealed(b"x");
        assert_eq!(open(b"wrong horse!", &blob), Err(BackupError::AuthFailed));
        assert_eq!(open(b"", &blob), Err(BackupError::AuthFailed));
    }

    #[test]
    fn any_header_or_body_change_fails_authentication() {
        let blob = sealed(b"payload");
        // Flip one byte in each region: header salt, nonce, iteration count, and ciphertext.
        for idx in [6usize, 10, 26, HEADER_LEN + 2] {
            let mut tampered = blob.clone();
            tampered[idx] ^= 0x01;
            assert!(open(b"correct horse", &tampered).is_err(), "byte {idx}");
        }
    }

    #[test]
    fn truncated_and_foreign_inputs_are_rejected() {
        let blob = sealed(b"abc");
        assert_eq!(open(b"correct horse", &blob[..HEADER_LEN - 1]), Err(BackupError::Truncated));
        assert_eq!(
            open(b"correct horse", &blob[..blob.len() - 1]),
            Err(BackupError::Truncated)
        );
        let mut bad_magic = blob.clone();
        bad_magic[0] = b'X';
        assert_eq!(open(b"correct horse", &bad_magic), Err(BackupError::BadMagic));
        let mut bad_version = blob.clone();
        bad_version[4] = 2;
        assert_eq!(open(b"correct horse", &bad_version), Err(BackupError::UnsupportedVersion(2)));
        let mut bad_kdf = blob.clone();
        bad_kdf[5] = 9;
        assert_eq!(open(b"correct horse", &bad_kdf), Err(BackupError::UnsupportedKdf(9)));
    }

    #[test]
    fn absurd_iteration_counts_are_refused_before_any_work() {
        let mut blob = sealed(b"abc");
        blob[6..10].copy_from_slice(&(MAX_ITERATIONS + 1).to_le_bytes());
        assert_eq!(
            open(b"correct horse", &blob),
            Err(BackupError::IterationsOutOfRange(MAX_ITERATIONS + 1))
        );
        assert_eq!(
            seal(b"correct horse", b"x", 0, &SALT, &NONCE),
            Err(BackupError::IterationsOutOfRange(0))
        );
    }

    #[test]
    fn short_passphrase_is_refused_on_export() {
        assert_eq!(
            seal(b"short", b"x", FAST, &SALT, &NONCE),
            Err(BackupError::PassphraseTooShort)
        );
    }

    #[test]
    fn bundle_round_trips_and_keeps_unknown_sections() {
        let settings = b"S".to_vec();
        let future = b"??".to_vec();
        let bundle = encode_bundle(&[(SECTION_SETTINGS, &settings), (0x42, &future)]);
        let sections = decode_bundle(&bundle).unwrap();
        assert_eq!(find_section(&sections, SECTION_SETTINGS), Some(&b"S"[..]));
        assert_eq!(find_section(&sections, 0x42), Some(&b"??"[..]));
        assert_eq!(find_section(&sections, 0x99), None);
    }

    #[test]
    fn truncated_bundle_is_an_error_not_a_panic() {
        let bundle = encode_bundle(&[(SECTION_SETTINGS, b"hello")]);
        for cut in 1..bundle.len() {
            assert_eq!(decode_bundle(&bundle[..cut]), Err(BackupError::BadBundle), "cut {cut}");
        }
        assert_eq!(decode_bundle(&[]).unwrap(), vec![]);
    }

    #[test]
    fn settings_export_import_round_trip() {
        let mut s = Settings::default();
        s.node_name = "Kitchen".into();
        s.brightness = 9;
        s.speaker_volume = 40;
        let blob = export_settings(b"correct horse", &s, FAST, &SALT, &NONCE).unwrap();
        assert_eq!(import_settings(b"correct horse", &blob).unwrap(), s);
    }

    #[test]
    fn settings_import_rejects_wrong_passphrase_and_tampering() {
        let s = Settings::default();
        let blob = export_settings(b"correct horse", &s, FAST, &SALT, &NONCE).unwrap();
        assert_eq!(import_settings(b"wrong horse!", &blob), Err(BackupError::AuthFailed));
        let mut tampered = blob.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x80;
        assert!(import_settings(b"correct horse", &tampered).is_err());
    }

    #[test]
    fn bundle_without_settings_section_is_reported() {
        let bundle = encode_bundle(&[(0x42, b"future")]);
        let blob = seal(b"correct horse", &bundle, FAST, &SALT, &NONCE).unwrap();
        assert_eq!(import_settings(b"correct horse", &blob), Err(BackupError::MissingSettings));
    }

    #[test]
    fn damaged_settings_section_is_reported() {
        let bundle = encode_bundle(&[(SECTION_SETTINGS, b"not a settings record")]);
        let blob = seal(b"correct horse", &bundle, FAST, &SALT, &NONCE).unwrap();
        assert_eq!(import_settings(b"correct horse", &blob), Err(BackupError::BadSettings));
    }

    #[test]
    fn settings_from_a_newer_image_are_refused() {
        let mut body = Settings::default().encode();
        // Bump the version byte, then re-seal the CRC trailer so only the version differs.
        body[4] = 2;
        let n = body.len();
        let crc = crate::crc::crc32(&body[..n - 4]);
        body[n - 4..].copy_from_slice(&crc.to_le_bytes());
        let bundle = encode_bundle(&[(SECTION_SETTINGS, &body)]);
        let blob = seal(b"correct horse", &bundle, FAST, &SALT, &NONCE).unwrap();
        assert_eq!(import_settings(b"correct horse", &blob), Err(BackupError::NewerSettings(2)));
    }

    #[test]
    fn backup_names_round_trip_and_reject_foreign_files() {
        assert_eq!(backup_file_name(1).as_deref(), Some("BKP00001.MBK"));
        assert_eq!(backup_file_name(99_999).as_deref(), Some("BKP99999.MBK"));
        assert_eq!(backup_file_name(0), None);
        assert_eq!(backup_file_name(100_000), None);
        assert_eq!(parse_backup_index("BKP00042.MBK"), Some(42));
        assert_eq!(parse_backup_index("bkp00042.mbk"), Some(42));
        assert_eq!(parse_backup_index("BKP0042.MBK"), None);
        assert_eq!(parse_backup_index("BKP00000.MBK"), None);
        assert_eq!(parse_backup_index("BKP0004X.MBK"), None);
        assert_eq!(parse_backup_index("BKP00042.BIN"), None);
        assert_eq!(parse_backup_index("README.TXT"), None);
    }

    #[test]
    fn next_index_takes_the_maximum_not_the_last_entry() {
        let names = ["BKP00003.MBK", "BKP00010.MBK", "BKP00002.MBK", "junk.bin"];
        assert_eq!(highest_backup_index(names.iter().copied()), 10);
        assert_eq!(highest_backup_index(core::iter::empty()), 0);
    }

    #[test]
    fn full_pipeline_bundle_inside_backup() {
        let bundle = encode_bundle(&[(SECTION_SETTINGS, b"settings-record")]);
        let blob = sealed(&bundle);
        let plain = open(b"correct horse", &blob).unwrap();
        let sections = decode_bundle(&plain).unwrap();
        assert_eq!(
            find_section(&sections, SECTION_SETTINGS),
            Some(&b"settings-record"[..])
        );
    }
}
