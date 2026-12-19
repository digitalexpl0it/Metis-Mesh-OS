//! `sign-firmware`: key generation, signing, and verification for firmware images that the
//! device installs from the microSD card.
//!
//! The secret key is a 32-byte Ed25519 seed stored as hex with mode 0600. It must live
//! outside any git repository; `keygen` and `sign` refuse to use a key inside one.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ed25519_compact::{KeyPair, Seed};
use metis_mesh_core::ota::{
    self, ImageHasher, ImageLenError, SigFileError, ESP_IMAGE_MAGIC, SIG_FILE_LEN,
};

const USAGE: &str = "\
sign-firmware: MetisMesh OS firmware signing

USAGE:
  sign-firmware keygen --secret <FILE> [--public <FILE>]
  sign-firmware pubkey --secret <FILE>
  sign-firmware sign   --secret <FILE> --image <BIN> --out <SIG> [--force]
  sign-firmware verify --public <HEX-OR-FILE> --image <BIN> --sig <SIG>
  sign-firmware pack-blob --in <FILE> --out <BLOB>
  sign-firmware build-packs --out <DIR> [--market-out <DIR>]
  sign-firmware build-sample-apps --out <DIR> [--secret <FILE>]
  sign-firmware verify-app --in <FILE> [--public <HEX-OR-FILE>]
  sign-firmware sign-catalog --secret <FILE> --catalog <JSON> [--out <SIG>] [--force]
  sign-firmware verify-catalog --public <HEX-OR-FILE> --catalog <JSON> --sig <SIG>

The secret key file is created with mode 0600 and must stay outside the repository.
Do not commit firmware .bin files or secret keys.
";

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match run(&argv) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(argv: &[String]) -> Result<(), String> {
    let Some((command, rest)) = argv.split_first() else {
        print!("{USAGE}");
        return Err("missing command".into());
    };
    match command.as_str() {
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(())
        }
        "keygen" => keygen(&Args::parse(rest)?),
        "pubkey" => pubkey(&Args::parse(rest)?),
        "sign" => sign(&Args::parse(rest)?),
        "verify" => verify(&Args::parse(rest)?),
        "pack-blob" => pack_blob(&Args::parse(rest)?),
        "build-packs" => build_packs(&Args::parse(rest)?),
        "build-sample-apps" => build_sample_apps(&Args::parse(rest)?),
        "verify-app" => verify_app(&Args::parse(rest)?),
        "sign-catalog" => sign_catalog(&Args::parse(rest)?),
        "verify-catalog" => verify_catalog_cmd(&Args::parse(rest)?),
        other => Err(format!("unknown command `{other}`\n\n{USAGE}")),
    }
}

#[derive(Default)]
struct Args {
    values: Vec<(String, String)>,
    force: bool,
}

impl Args {
    fn parse(rest: &[String]) -> Result<Self, String> {
        let mut out = Self::default();
        let mut i = 0;
        while i < rest.len() {
            let arg = &rest[i];
            let Some(name) = arg.strip_prefix("--") else {
                return Err(format!("unexpected argument `{arg}`"));
            };
            if name == "force" {
                out.force = true;
                i += 1;
                continue;
            }
            match rest.get(i + 1) {
                Some(value) if !value.starts_with("--") => {
                    out.values.push((name.to_string(), value.clone()));
                    i += 2;
                }
                _ => return Err(format!("--{name} needs a value")),
            }
        }
        Ok(out)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn require(&self, name: &str) -> Result<&str, String> {
        self.value(name)
            .ok_or_else(|| format!("missing --{name}"))
    }
}

fn keygen(args: &Args) -> Result<(), String> {
    let secret_path = PathBuf::from(args.require("secret")?);
    refuse_if_in_repo(&secret_path)?;
    let seed = random_seed()?;
    write_new_secret(&secret_path, &seed)?;

    let kp = KeyPair::from_seed(Seed::new(seed));
    let public_hex = hex_encode(&*kp.pk);
    if let Some(public_path) = args.value("public") {
        write_new_file(Path::new(public_path), format!("{public_hex}\n").as_bytes())?;
        println!("public key written to {public_path}");
    }
    println!("secret key written to {} (mode 0600)", secret_path.display());
    println!("public key: {public_hex}");
    print_firmware_snippet(&public_hex);
    Ok(())
}

fn pubkey(args: &Args) -> Result<(), String> {
    let seed = read_secret(Path::new(args.require("secret")?))?;
    let kp = KeyPair::from_seed(Seed::new(seed));
    let public_hex = hex_encode(&*kp.pk);
    println!("public key: {public_hex}");
    print_firmware_snippet(&public_hex);
    Ok(())
}

fn sign(args: &Args) -> Result<(), String> {
    let secret_path = PathBuf::from(args.require("secret")?);
    let image_path = PathBuf::from(args.require("image")?);
    let out_path = PathBuf::from(args.require("out")?);

    let seed = read_secret(&secret_path)?;
    let kp = KeyPair::from_seed(Seed::new(seed));
    let (file, digest, len) = sign_image_file(&kp, &image_path)?;

    write_output(&out_path, &file, args.force)?;
    println!("signed {} ({len} bytes)", image_path.display());
    println!("sha256: {}", hex_encode(&digest));
    println!("wrote {}", out_path.display());
    Ok(())
}

fn verify(args: &Args) -> Result<(), String> {
    let public = parse_public(args.require("public")?)?;
    let image_path = PathBuf::from(args.require("image")?);
    let sig_path = PathBuf::from(args.require("sig")?);
    let sig_bytes = fs::read(&sig_path).map_err(|e| format!("read {}: {e}", sig_path.display()))?;
    let (digest, len) = hash_path(&image_path)?;
    verify_parts(&public, len, &digest, &sig_bytes)?;
    println!("OK: {} matches {}", image_path.display(), sig_path.display());
    println!("sha256: {}", hex_encode(&digest));
    Ok(())
}

fn sign_catalog(args: &Args) -> Result<(), String> {
    use metis_mesh_core::mapp::{
        catalog_signing_message, encode_catalog_sig_file, parse_catalog_json,
        verify_catalog_signature,
    };
    use sha2::{Digest, Sha256};

    let secret_path = PathBuf::from(args.require("secret")?);
    let catalog_path = PathBuf::from(args.require("catalog")?);
    let out_path = PathBuf::from(args.value("out").unwrap_or("catalog.json.sig"));

    let seed = read_secret(&secret_path)?;
    let kp = KeyPair::from_seed(Seed::new(seed));
    let json = fs::read(&catalog_path)
        .map_err(|e| format!("read {}: {e}", catalog_path.display()))?;
    let text = core::str::from_utf8(&json).map_err(|_| "catalog is not UTF-8".to_string())?;
    let cat = parse_catalog_json(text).map_err(|e| format!("catalog parse: {e:?}"))?;
    if cat.schema < 2 {
        return Err("catalog schema must be 2+ with per-entry sha256 before signing".into());
    }

    let digest: [u8; 32] = Sha256::digest(&json).into();
    let len = u32::try_from(json.len()).map_err(|_| "catalog too large".to_string())?;
    let signature = kp.sk.sign(catalog_signing_message(len, &digest), None);
    let mut raw = [0u8; 64];
    raw.copy_from_slice(signature.as_ref());
    let file = encode_catalog_sig_file(&raw);
    verify_catalog_signature(&*kp.pk, &json, &file)
        .map_err(|e| format!("self-check failed: {e:?}"))?;
    write_output(&out_path, &file, args.force)?;
    println!("signed {} ({} bytes)", catalog_path.display(), json.len());
    println!("sha256: {}", hex_encode(&digest));
    println!("wrote {}", out_path.display());
    Ok(())
}

fn verify_catalog_cmd(args: &Args) -> Result<(), String> {
    use metis_mesh_core::mapp::verify_catalog_signature;
    use sha2::{Digest, Sha256};

    let public = parse_public(args.require("public")?)?;
    let catalog_path = PathBuf::from(args.require("catalog")?);
    let sig_path = PathBuf::from(args.require("sig")?);
    let json = fs::read(&catalog_path)
        .map_err(|e| format!("read {}: {e}", catalog_path.display()))?;
    let sig = fs::read(&sig_path).map_err(|e| format!("read {}: {e}", sig_path.display()))?;
    verify_catalog_signature(&public, &json, &sig)
        .map_err(|e| format!("catalog signature invalid: {e:?}"))?;
    let digest = Sha256::digest(&json);
    println!(
        "OK: {} matches {}",
        catalog_path.display(),
        sig_path.display()
    );
    println!("sha256: {}", hex_encode(digest.as_slice()));
    Ok(())
}

/// Hashes the image and signs it, then checks the result with the matching public key.
/// Returns the signature file bytes, the image digest, and the image length.
fn sign_image_file(
    kp: &KeyPair,
    image_path: &Path,
) -> Result<([u8; SIG_FILE_LEN], [u8; 32], u32), String> {
    let (digest, len) = hash_path(image_path)?;
    let signature = kp.sk.sign(ota::signing_message(len, &digest), None);
    let mut raw = [0u8; 64];
    raw.copy_from_slice(signature.as_ref());
    if !ota::verify_firmware(&*kp.pk, len, &digest, &raw) {
        return Err("self-check failed after signing; nothing was written".into());
    }
    Ok((ota::encode_sig_file(&raw), digest, len))
}

/// Verifies a `update.sig` file (bytes) against a public key and an image digest and length.
fn verify_parts(
    public: &[u8; 32],
    len: u32,
    digest: &[u8; 32],
    sig_bytes: &[u8],
) -> Result<(), String> {
    let raw = ota::parse_sig_file(sig_bytes).map_err(describe_sig_error)?;
    if ota::verify_firmware(public, len, digest, &raw) {
        Ok(())
    } else {
        Err("signature does NOT match this image and key".into())
    }
}

fn describe_sig_error(e: SigFileError) -> String {
    match e {
        SigFileError::Truncated => "signature file is truncated".into(),
        SigFileError::BadMagic => "signature file has the wrong magic".into(),
        SigFileError::UnsupportedVersion(v) => format!("signature file version {v} is not supported"),
    }
}

/// Streams an image from disk through SHA-256, checking its size and ESP image magic.
fn hash_path(path: &Path) -> Result<([u8; 32], u32), String> {
    let meta = fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    let size = meta.len();
    if size > u64::from(u32::MAX) {
        return Err("image is too large to be firmware".into());
    }
    let file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    hash_stream(file, size as u32)
}

/// Hashes exactly `expected_len` bytes from `reader`. Used for files and in tests.
fn hash_stream(mut reader: impl Read, expected_len: u32) -> Result<([u8; 32], u32), String> {
    ota::check_image_len(expected_len).map_err(|e| match e {
        ImageLenError::TooSmall => "image is too small to be firmware".to_string(),
        ImageLenError::TooLarge => "image is larger than the 5 MiB app slot".to_string(),
    })?;
    let mut hasher = ImageHasher::new();
    let mut buf = vec![0u8; 4096];
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("read image: {e}"))?;
        if n == 0 {
            break;
        }
        if hasher.is_empty() && buf[0] != ESP_IMAGE_MAGIC {
            return Err("image does not start with the ESP image magic (0xE9)".into());
        }
        hasher.update(&buf[..n]);
    }
    let (digest, len) = hasher.finish();
    if len != expected_len {
        return Err(format!(
            "image changed while reading (expected {expected_len} bytes, read {len})"
        ));
    }
    Ok((digest, len))
}

/// Keys inside a git work tree are too easy to commit. Refuse them outright.
fn refuse_if_in_repo(path: &Path) -> Result<(), String> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let parent = fs::canonicalize(&parent)
        .map_err(|e| format!("resolve {}: {e}", parent.display()))?;
    if let Some(repo) = parent.ancestors().find(|a| a.join(".git").exists()) {
        return Err(format!(
            "refusing to use a secret key inside the git repository at {}; choose a path outside it",
            repo.display()
        ));
    }
    Ok(())
}

fn random_seed() -> Result<[u8; 32], String> {
    let mut seed = [0u8; 32];
    let mut urandom = File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
    urandom
        .read_exact(&mut seed)
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    Ok(seed)
}

fn write_new_secret(path: &Path, seed: &[u8; 32]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => {
                format!("{} already exists; refusing to overwrite a key", path.display())
            }
            _ => format!("create {}: {e}", path.display()),
        })?;
    let result = file
        .write_all(format!("{}\n", hex_encode(seed)).as_bytes())
        .and_then(|_| file.sync_all());
    if let Err(e) = result {
        // Do not leave a truncated key behind: it would block a fresh keygen and fail signing.
        drop(file);
        let _ = fs::remove_file(path);
        return Err(format!("write {}: {e}", path.display()));
    }
    Ok(())
}

fn read_secret(path: &Path) -> Result<[u8; 32], String> {
    refuse_if_in_repo(path)?;
    let meta = fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "{} is readable by other users; run `chmod 600 {}`",
            path.display(),
            path.display()
        ));
    }
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let bytes = hex_decode(text.trim())?;
    <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| "secret key must be 32 bytes".to_string())
}

fn parse_public(arg: &str) -> Result<[u8; 32], String> {
    let text = if Path::new(arg).is_file() {
        fs::read_to_string(arg).map_err(|e| format!("read {arg}: {e}"))?
    } else if arg.len() == 64 {
        arg.to_string()
    } else {
        return Err(format!(
            "--public must be a 64-character hex key or a file containing one (got `{arg}`)"
        ));
    };
    let bytes = hex_decode(text.trim())?;
    <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| "public key must be 32 bytes".to_string())
}

/// Wraps a raw asset file (e.g. `emoji.pack`) with the 16-byte `MMBL` v1 + CRC32 header
/// expected by `metis_mesh_core::flash_blob::FlashBlob` so it can be flashed straight into
/// internal flash over USB (`espflash write-bin ... 0xAC0000 emoji.blob`).
fn pack_blob(args: &Args) -> Result<(), String> {
    let in_path = Path::new(args.require("in")?);
    let out_path = Path::new(args.require("out")?);
    let payload = fs::read(in_path).map_err(|e| format!("read {}: {e}", in_path.display()))?;
    if payload.is_empty() {
        return Err("input file is empty".into());
    }
    const MAX_EMOJI_BLOB_PAYLOAD: usize = 288 * 4096 - 16;
    if payload.len() > MAX_EMOJI_BLOB_PAYLOAD {
        return Err(format!(
            "payload too large ({} bytes, max {} bytes for 288-sector emoji slot)",
            payload.len(),
            MAX_EMOJI_BLOB_PAYLOAD
        ));
    }
    let crc = metis_mesh_core::crc::crc32(&payload);
    let mut out = Vec::with_capacity(16 + payload.len() + 3);
    out.extend_from_slice(b"MMBL");
    out.push(1u8);
    out.extend_from_slice(&[0u8; 3]);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&payload);
    while out.len() % 4 != 0 {
        out.push(0xFF);
    }
    write_output(out_path, &out, args.force)?;
    println!(
        "packed {} ({} bytes, crc32=0x{crc:08x}) -> {} ({} bytes)",
        in_path.display(),
        payload.len(),
        out_path.display(),
        out.len()
    );
    Ok(())
}

/// Writes the signature atomically, refusing to replace an existing file unless `--force`.
fn write_output(path: &Path, bytes: &[u8], force: bool) -> Result<(), String> {
    if path.exists() && !force {
        return Err(format!("{} exists; pass --force to replace it", path.display()));
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename to {}: {e}", path.display())
    })
}

fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("write {}: {e}", path.display()))
}

fn print_firmware_snippet(public_hex: &str) {
    let bytes = hex_decode(public_hex).unwrap_or_default();
    let list = bytes
        .iter()
        .map(|b| format!("0x{b:02x}"))
        .collect::<Vec<_>>()
        .join(", ");
    println!();
    println!("To trust this key, set in crates/metis-mesh-firmware/src/installer.rs:");
    println!("pub const FIRMWARE_PUBLIC_KEY: Option<[u8; 32]> = Some([{list}]);");
}

fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(text: &str) -> Result<Vec<u8>, String> {
    if text.len() % 2 != 0 {
        return Err("hex text has an odd length".into());
    }
    text.as_bytes()
        .chunks(2)
        .map(|pair| {
            let hi = hex_nibble(pair[0])?;
            let lo = hex_nibble(pair[1])?;
            Ok((hi << 4) | lo)
        })
        .collect()
}

fn hex_nibble(c: u8) -> Result<u8, String> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(format!("invalid hex character `{}`", c as char)),
    }
}

/// Generates the official starter Language Packs (`LANG/ES.LPK`, `DE.LPK`, `FR.LPK`) and the
/// built-in Theme Packs (`THEMES/CYAN|AMBER|DAYLIGHT|HICON|SOLAR|NORDIC|EMERALD.THE`) into
/// `--out <DIR>`.
/// Filenames use 8.3-clean names so they copy cleanly onto FAT32 microSD cards as well as LittleFS.
fn build_packs(args: &Args) -> Result<(), String> {
    use metis_mesh_core::lang_pack::{self, LangEntry, LangPack};
    use metis_mesh_core::theme_pack::{self, ThemePack};

    let out_dir = PathBuf::from(args.require("out")?);
    let lang_dir = out_dir.join("LANG");
    let theme_dir = out_dir.join("THEMES");
    fs::create_dir_all(&lang_dir).map_err(|e| format!("create {}: {e}", lang_dir.display()))?;
    fs::create_dir_all(&theme_dir).map_err(|e| format!("create {}: {e}", theme_dir.display()))?;

    // MCU software renderer only embeds glyphs from .slint literals (+ ASCII).
    // Seeding Latin-1 / CJK into flash blows the OTA budget, so pack strings are
    // folded to ASCII lookalikes (Español → Espanol) while staying readable.
    let fold_ascii = |s: &str| -> String {
        let mut out = String::with_capacity(s.len());
        for ch in s.chars() {
            match ch {
                'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => out.push('A'),
                'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => out.push('a'),
                'Ç' => out.push('C'),
                'ç' => out.push('c'),
                'È' | 'É' | 'Ê' | 'Ë' => out.push('E'),
                'è' | 'é' | 'ê' | 'ë' => out.push('e'),
                'Ì' | 'Í' | 'Î' | 'Ï' => out.push('I'),
                'ì' | 'í' | 'î' | 'ï' => out.push('i'),
                'Ñ' => out.push('N'),
                'ñ' => out.push('n'),
                'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' => out.push('O'),
                'ò' | 'ó' | 'ô' | 'õ' | 'ö' => out.push('o'),
                'Ù' | 'Ú' | 'Û' | 'Ü' => out.push('U'),
                'ù' | 'ú' | 'û' | 'ü' => out.push('u'),
                'Ý' | 'Ÿ' => out.push('Y'),
                'ý' | 'ÿ' => out.push('y'),
                'ß' => out.push_str("ss"),
                '…' => out.push_str("..."),
                c if c.is_ascii() => out.push(c),
                // Drop remaining non-ASCII (e.g. legacy CJK) rather than blank glyphs.
                _ => {}
            }
        }
        out
    };

    let mk_lang = |code: &str, name: &str, pairs: &[(&str, &str)]| LangPack {
        code: code.to_string(),
        name: fold_ascii(name),
        entries: pairs
            .iter()
            .map(|(k, v)| LangEntry {
                key: (*k).to_string(),
                value: fold_ascii(v),
            })
            .collect(),
    };

    let lang_packs = [
        (
            "ES.LPK",
            mk_lang(
                "es",
                "Español",
                &[
                    ("settings", "Ajustes"),
                    ("chats", "Mensajes"),
                    ("channels", "Canales"),
                    ("dms", "Directos"),
                    ("mentions", "Menciones"),
                    ("contacts", "Contactos"),
                    ("map", "Mapa"),
                    ("sec-display-lock", "PANTALLA, BLOQUEO Y EQUIPO"),
                    ("profile-general", "Perfil e ID"),
                    ("sub-profile", "Nombre, Clave, QR"),
                    ("radio-mesh", "Radio y Malla"),
                    ("sub-radio", "LoRa, Rutas, Señal"),
                    ("contact-mgmt", "Contactos"),
                    ("sub-contacts", "Bloqueados, Favs, Hist."),
                    ("connections", "Conexiones"),
                    ("display-theme", "Pantalla y Tema"),
                    ("sub-display", "Brillo, Tiempo, Tema"),
                    ("lock-screen", "Bloqueo"),
                    ("sub-lock", "PIN, Mantener 3s"),
                    ("sound-keyboard", "Sonido y Teclas"),
                    ("sub-sound", "Alertas, Luz Teclado"),
                    ("clock-time-lang", "Reloj e Idioma"),
                    ("sub-clock", "12h/24h, Zona, Idioma"),
                    ("system", "Sistema"),
                    ("sub-system", "Historial, SD, Copias, Reset"),
                    ("battery-device", "Batería y Equipo"),
                    ("sub-battery", "Ahorro, SD, Firmware ESP32-S3"),
                    ("clock-format", "Formato de Hora"),
                    ("gnss-sync", "Sinc. GNSS"),
                    ("gnss-sync-sub", "Auto-sinc. por GPS"),
                    ("wifi-ntp-sub", "Sinc. Wi-Fi guardado"),
                    ("sync-now", "Sincronizar"),
                    ("search-label", "Buscar"),
                    ("set-label", "Ajustar"),
                    ("auto-clock-sub", "Usando reloj automático"),
                    ("timezone", "Zona Horaria"),
                    ("manual-time", "Hora Manual"),
                    ("sync-wifi-time", "Sincronizar Hora Wi-Fi"),
                    ("language-label", "Idioma"),
                    ("select-language", "Seleccionar Idioma"),
                    ("quick-settings", "Ajustes Rápidos"),
                    ("type-message", "Escribir mensaje…"),
                    ("filter-all", "Todos"),
                    ("block-label", "Bloquear"),
                    ("delete-label", "Eliminar"),
                    ("unlock-hint", "Desliza arriba o mantén 3s"),
                ],
            ),
        ),
        (
            "DE.LPK",
            mk_lang(
                "de",
                "Deutsch",
                &[
                    ("settings", "Einstellungen"),
                    ("chats", "Nachrichten"),
                    ("channels", "Kanäle"),
                    ("dms", "Direkt"),
                    ("mentions", "Erwähnungen"),
                    ("contacts", "Kontakte"),
                    ("map", "Karte"),
                    ("sec-display-lock", "ANZEIGE, SPERRE & GERÄT"),
                    ("profile-general", "Profil & ID"),
                    ("sub-profile", "Name, Schlüssel, QR"),
                    ("radio-mesh", "Funk & Mesh"),
                    ("sub-radio", "LoRa, Routing, Signal"),
                    ("contact-mgmt", "Kontakte"),
                    ("sub-contacts", "Blockiert, Favs, Verlauf"),
                    ("connections", "Verbindungen"),
                    ("display-theme", "Anzeige & Design"),
                    ("sub-display", "Helligkeit, Zeit, Design"),
                    ("lock-screen", "Sperrbildschirm"),
                    ("sub-lock", "PIN, 3s Halten"),
                    ("sound-keyboard", "Ton & Tasten"),
                    ("sub-sound", "Töne, Tastaturlicht"),
                    ("clock-time-lang", "Uhr & Sprache"),
                    ("sub-clock", "12h/24h, Zone, Sprache"),
                    ("system", "System"),
                    ("sub-system", "Verlauf, SD, Backup, Reset"),
                    ("battery-device", "Akku & Gerät"),
                    ("sub-battery", "Sparmodus, SD, ESP32-S3 Firmware"),
                    ("clock-format", "Zeitformat"),
                    ("gnss-sync", "GNSS-Sync"),
                    ("gnss-sync-sub", "Auto-Sync über GPS"),
                    ("wifi-ntp-sub", "Sync über WLAN"),
                    ("sync-now", "Jetzt sync."),
                    ("search-label", "Suchen"),
                    ("set-label", "Setzen"),
                    ("auto-clock-sub", "Automatische Uhr aktiv"),
                    ("timezone", "Zeitzone"),
                    ("manual-time", "Manuelle Zeit"),
                    ("sync-wifi-time", "Zeit über WLAN sync."),
                    ("language-label", "Sprache"),
                    ("select-language", "Sprache Wählen"),
                    ("quick-settings", "Schnelleinstellungen"),
                    ("type-message", "Nachricht schreiben…"),
                    ("filter-all", "Alle"),
                    ("block-label", "Blockieren"),
                    ("delete-label", "Löschen"),
                    ("unlock-hint", "Hochwischen oder 3s halten"),
                ],
            ),
        ),
        (
            "FR.LPK",
            mk_lang(
                "fr",
                "Français",
                &[
                    ("settings", "Paramètres"),
                    ("chats", "Messages"),
                    ("channels", "Canaux"),
                    ("dms", "Directs"),
                    ("mentions", "Mentions"),
                    ("contacts", "Contacts"),
                    ("map", "Carte"),
                    ("sec-display-lock", "AFFICHAGE, VERROUILLAGE"),
                    ("profile-general", "Profil & ID"),
                    ("sub-profile", "Nom, Clé, QR"),
                    ("radio-mesh", "Radio & Mesh"),
                    ("sub-radio", "LoRa, Routage, Signal"),
                    ("contact-mgmt", "Contacts"),
                    ("sub-contacts", "Bloqués, Favs, Hist."),
                    ("connections", "Connexions"),
                    ("display-theme", "Affichage & Thème"),
                    ("sub-display", "Luminosité, Thème"),
                    ("lock-screen", "Verrouillage"),
                    ("sub-lock", "PIN, Maintien 3s"),
                    ("sound-keyboard", "Son & Clavier"),
                    ("sub-sound", "Alertes, Rétroéclairage"),
                    ("clock-time-lang", "Horloge & Langue"),
                    ("sub-clock", "12h/24h, Fuseau, Langue"),
                    ("system", "Système"),
                    ("sub-system", "Historique, SD, Sauvegarde"),
                    ("battery-device", "Batterie & Appareil"),
                    ("sub-battery", "Éco, SD, Firmware ESP32-S3"),
                    ("clock-format", "Format de l'Heure"),
                    ("gnss-sync", "Synchro GNSS"),
                    ("gnss-sync-sub", "Auto-synchro GPS"),
                    ("wifi-ntp-sub", "Synchro Wi-Fi enregistré"),
                    ("sync-now", "Synchroniser"),
                    ("search-label", "Chercher"),
                    ("set-label", "Régler"),
                    ("auto-clock-sub", "Horloge automatique active"),
                    ("timezone", "Fuseau Horaire"),
                    ("manual-time", "Heure Manuelle"),
                    ("sync-wifi-time", "Synchro Heure Wi-Fi"),
                    ("language-label", "Langue"),
                    ("select-language", "Choisir la Langue"),
                    ("quick-settings", "Réglages Rapides"),
                    ("type-message", "Écrire un message…"),
                    ("filter-all", "Tous"),
                    ("block-label", "Bloquer"),
                    ("delete-label", "Supprimer"),
                    ("unlock-hint", "Glisser ou maintenir 3s"),
                ],
            ),
        ),
    ];

    for (file, pack) in &lang_packs {
        let raw = lang_pack::encode(pack);
        let p = lang_dir.join(file);
        fs::write(&p, &raw).map_err(|e| format!("write {}: {e}", p.display()))?;
        println!("wrote {} ({} bytes)", p.display(), raw.len());
    }

    // The former Settings presets are now regular built-in packs. Each one is written with a
    // complete palette (resolved against the OS defaults) so previews never depend on
    // fallback colors.
    let theme_packs = [
        (
            "CYAN.THE",
            ThemePack {
                name: "Cyan Steel".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                card_gradient: Some(true),
                bg_mode: Some("Gradient".into()),
                bg_solid: Some(0xFF0E2140),
                bg_grad_start: Some(0xFF16335E),
                bg_grad_end: Some(0xFF081224),
                card_tint: Some(0xCC0D1D38),
                accent: Some(0xFF38BDF8),
                accent_soft: Some(0x331D4ED8),
                ..ThemePack::default()
            },
        ),
        (
            "AMBER.THE",
            ThemePack {
                name: "Amber Night".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                card_gradient: Some(true),
                bg_mode: Some("Gradient".into()),
                bg_solid: Some(0xFF2B1D0E),
                bg_grad_start: Some(0xFF3B240C),
                bg_grad_end: Some(0xFF120B05),
                card_tint: Some(0xCC291C0E),
                accent: Some(0xFFF59E0B),
                accent_soft: Some(0x33D97706),
                ..ThemePack::default()
            },
        ),
        (
            "DAYLIGHT.THE",
            ThemePack {
                name: "Daylight Crisp".into(),
                author: "Metis".into(),
                light_mode: Some(true),
                card_gradient: Some(true),
                bg_mode: Some("Gradient".into()),
                bg_solid: Some(0xFFE8EEF6),
                bg_grad_start: Some(0xFFDBEAFE),
                bg_grad_end: Some(0xFFCBD5E1),
                card_tint: Some(0xC8FFFFFF),
                accent: Some(0xFF3B82F6),
                accent_soft: Some(0x332563EB),
                ..ThemePack::default()
            },
        ),
        (
            "HICON.THE",
            ThemePack {
                name: "High Contrast".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                high_contrast: Some(true),
                card_gradient: Some(false),
                bg_mode: Some("Black".into()),
                accent: Some(0xFF38BDF8),
                accent_soft: Some(0x331D4ED8),
                ..ThemePack::default()
            },
        ),
        (
            "SOLAR.THE",
            ThemePack {
                name: "Solar Amber".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                card_gradient: Some(true),
                bg_mode: Some("Gradient".into()),
                bg_grad_start: Some(0xFF2B1B0E),
                bg_grad_end: Some(0xFF0C0804),
                card_tint: Some(0xCC24160A),
                accent: Some(0xFFF59E0B),
                accent_soft: Some(0x33D97706),
                ..ThemePack::default()
            },
        ),
        (
            "NORDIC.THE",
            ThemePack {
                name: "Nordic Frost".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                card_gradient: Some(true),
                bg_mode: Some("Gradient".into()),
                bg_grad_start: Some(0xFF2E3440),
                bg_grad_end: Some(0xFF1B2028),
                card_tint: Some(0xCC3B4252),
                accent: Some(0xFF88C0D0),
                accent_soft: Some(0x335E81AC),
                ..ThemePack::default()
            },
        ),
        (
            "EMERALD.THE",
            ThemePack {
                name: "Emerald Night".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                card_gradient: Some(true),
                bg_mode: Some("Gradient".into()),
                bg_grad_start: Some(0xFF0B2E22),
                bg_grad_end: Some(0xFF04120D),
                card_tint: Some(0xCC0D281E),
                accent: Some(0xFF22C55E),
                accent_soft: Some(0x3316A34A),
                ..ThemePack::default()
            },
        ),
    ];

    for (file, pack) in &theme_packs {
        let full = ThemePack::from_resolved(
            &pack.name,
            &pack.author,
            &metis_mesh_core::theme::resolve_pack(Some(pack)),
        );
        let raw = theme_pack::encode(&full);
        let p = theme_dir.join(file);
        fs::write(&p, &raw).map_err(|e| format!("write {}: {e}", p.display()))?;
        println!("wrote {} ({} bytes)", p.display(), raw.len());
    }

    // Market-only packs (not seeded into firmware flash). Written when
    // `--market-out <DIR>` is set (typically `market/packs`).
    if let Some((_, market_root)) = args.values.iter().find(|(k, _)| k == "market-out") {
        write_market_packs(Path::new(market_root), &mk_lang)?;
    }

    Ok(())
}

/// Extra language + theme packs shipped via Metis Market (Wi‑Fi / catalog), not `BUILTIN_PACKS`.
fn write_market_packs(
    market_root: &Path,
    mk_lang: &dyn Fn(&str, &str, &[(&str, &str)]) -> metis_mesh_core::lang_pack::LangPack,
) -> Result<(), String> {
    use metis_mesh_core::lang_pack;
    use metis_mesh_core::theme_pack::{self, ThemePack};

    let lang_dir = market_root.join("LANG");
    let theme_dir = market_root.join("THEMES");
    fs::create_dir_all(&lang_dir).map_err(|e| format!("create {}: {e}", lang_dir.display()))?;
    fs::create_dir_all(&theme_dir).map_err(|e| format!("create {}: {e}", theme_dir.display()))?;

    let market_langs = [
        (
            "PT.LPK",
            mk_lang(
                "pt",
                "Português",
                &[
                    ("settings", "Definições"),
                    ("chats", "Mensagens"),
                    ("channels", "Canais"),
                    ("dms", "Diretos"),
                    ("mentions", "Menções"),
                    ("contacts", "Contactos"),
                    ("map", "Mapa"),
                    ("sec-display-lock", "ECRÃ, BLOQUEIO E EQUIPAMENTO"),
                    ("profile-general", "Perfil e ID"),
                    ("sub-profile", "Nome, Chave, QR"),
                    ("radio-mesh", "Rádio e Malha"),
                    ("sub-radio", "LoRa, Rotas, Sinal"),
                    ("contact-mgmt", "Contactos"),
                    ("sub-contacts", "Bloqueados, Favs, Hist."),
                    ("connections", "Ligações"),
                    ("display-theme", "Ecrã e Tema"),
                    ("sub-display", "Brilho, Tempo, Tema"),
                    ("lock-screen", "Bloqueio"),
                    ("sub-lock", "PIN, Manter 3s"),
                    ("sound-keyboard", "Som e Teclas"),
                    ("sub-sound", "Alertas, Luz Teclado"),
                    ("clock-time-lang", "Relógio e Idioma"),
                    ("sub-clock", "12h/24h, Fuso, Idioma"),
                    ("system", "Sistema"),
                    ("sub-system", "Histórico, SD, Cópias, Reset"),
                    ("battery-device", "Bateria e Equipamento"),
                    ("sub-battery", "Poupança, SD, Firmware ESP32-S3"),
                    ("clock-format", "Formato de Hora"),
                    ("gnss-sync", "Sinc. GNSS"),
                    ("gnss-sync-sub", "Auto-sinc. por GPS"),
                    ("wifi-ntp-sub", "Sinc. Wi-Fi guardado"),
                    ("sync-now", "Sincronizar"),
                    ("search-label", "Procurar"),
                    ("set-label", "Definir"),
                    ("auto-clock-sub", "Usando relógio automático"),
                    ("timezone", "Fuso Horário"),
                    ("manual-time", "Hora Manual"),
                    ("sync-wifi-time", "Sincronizar Hora Wi-Fi"),
                    ("language-label", "Idioma"),
                    ("select-language", "Selecionar Idioma"),
                    ("quick-settings", "Definições Rápidas"),
                    ("type-message", "Escrever mensagem…"),
                    ("filter-all", "Todos"),
                    ("block-label", "Bloquear"),
                    ("delete-label", "Eliminar"),
                    ("unlock-hint", "Desliza acima ou mantém 3s"),
                ],
            ),
        ),
        (
            "IT.LPK",
            mk_lang(
                "it",
                "Italiano",
                &[
                    ("settings", "Impostazioni"),
                    ("chats", "Messaggi"),
                    ("channels", "Canali"),
                    ("dms", "Diretti"),
                    ("mentions", "Menzioni"),
                    ("contacts", "Contatti"),
                    ("map", "Mappa"),
                    ("sec-display-lock", "SCHERMO, BLOCCO E DISPOSITIVO"),
                    ("profile-general", "Profilo e ID"),
                    ("sub-profile", "Nome, Chiave, QR"),
                    ("radio-mesh", "Radio e Mesh"),
                    ("sub-radio", "LoRa, Routing, Segnale"),
                    ("contact-mgmt", "Contatti"),
                    ("sub-contacts", "Bloccati, Preferiti, Storico"),
                    ("connections", "Connessioni"),
                    ("display-theme", "Schermo e Tema"),
                    ("sub-display", "Luminosità, Tempo, Tema"),
                    ("lock-screen", "Blocco"),
                    ("sub-lock", "PIN, Tieni 3s"),
                    ("sound-keyboard", "Suono e Tasti"),
                    ("sub-sound", "Avvisi, Luce Tastiera"),
                    ("clock-time-lang", "Orologio e Lingua"),
                    ("sub-clock", "12h/24h, Fuso, Lingua"),
                    ("system", "Sistema"),
                    ("sub-system", "Cronologia, SD, Backup, Reset"),
                    ("battery-device", "Batteria e Dispositivo"),
                    ("sub-battery", "Risparmio, SD, Firmware ESP32-S3"),
                    ("clock-format", "Formato Ora"),
                    ("gnss-sync", "Sinc. GNSS"),
                    ("gnss-sync-sub", "Auto-sinc. via GPS"),
                    ("wifi-ntp-sub", "Sinc. Wi-Fi salvato"),
                    ("sync-now", "Sincronizza"),
                    ("search-label", "Cerca"),
                    ("set-label", "Imposta"),
                    ("auto-clock-sub", "Orologio automatico attivo"),
                    ("timezone", "Fuso Orario"),
                    ("manual-time", "Ora Manuale"),
                    ("sync-wifi-time", "Sincronizza Ora Wi-Fi"),
                    ("language-label", "Lingua"),
                    ("select-language", "Seleziona Lingua"),
                    ("quick-settings", "Impostazioni Rapide"),
                    ("type-message", "Scrivi un messaggio…"),
                    ("filter-all", "Tutti"),
                    ("block-label", "Blocca"),
                    ("delete-label", "Elimina"),
                    ("unlock-hint", "Scorri su o tieni 3s"),
                ],
            ),
        ),
        (
            // MCU software renderer cannot embed CJK without blowing the OTA
            // budget; ship Latin labels until a flash/SD CJK font pack exists.
            "JA.LPK",
            mk_lang(
                "ja",
                "Japanese",
                &[
                    ("settings", "Settings"),
                    ("chats", "Messages"),
                    ("channels", "Channels"),
                    ("dms", "Direct"),
                    ("mentions", "Mentions"),
                    ("contacts", "Contacts"),
                    ("map", "Map"),
                    ("sec-display-lock", "DISPLAY, LOCK & DEVICE"),
                    ("profile-general", "Profile & ID"),
                    ("sub-profile", "Name, Key, QR"),
                    ("radio-mesh", "Radio & Mesh"),
                    ("sub-radio", "LoRa, Routing, Signal"),
                    ("contact-mgmt", "Contacts"),
                    ("sub-contacts", "Blocked, Favs, History"),
                    ("connections", "Connections"),
                    ("display-theme", "Display & Theme"),
                    ("sub-display", "Brightness, Time, Theme"),
                    ("lock-screen", "Lock Screen"),
                    ("sub-lock", "PIN, Hold 3s"),
                    ("sound-keyboard", "Sound & Keys"),
                    ("sub-sound", "Alerts, Keyboard Light"),
                    ("clock-time-lang", "Clock & Language"),
                    ("sub-clock", "12h/24h, Zone, Language"),
                    ("system", "System"),
                    ("sub-system", "History, SD, Backup, Reset"),
                    ("battery-device", "Battery & Device"),
                    ("sub-battery", "Saver, SD, ESP32-S3 Firmware"),
                    ("clock-format", "Clock Format"),
                    ("gnss-sync", "GNSS Sync"),
                    ("gnss-sync-sub", "Auto-sync from GPS"),
                    ("wifi-ntp-sub", "Sync from saved Wi-Fi"),
                    ("sync-now", "Sync Now"),
                    ("search-label", "Search"),
                    ("set-label", "Set"),
                    ("auto-clock-sub", "Using automatic clock"),
                    ("timezone", "Timezone"),
                    ("manual-time", "Manual Time"),
                    ("sync-wifi-time", "Sync Time from Wi-Fi"),
                    ("language-label", "Language"),
                    ("select-language", "Select Language"),
                    ("quick-settings", "Quick Settings"),
                    ("type-message", "Type message..."),
                    ("filter-all", "All"),
                    ("block-label", "Block"),
                    ("delete-label", "Delete"),
                    ("unlock-hint", "Swipe up or hold 3s"),
                ],
            ),
        ),
        (
            "NL.LPK",
            mk_lang(
                "nl",
                "Nederlands",
                &[
                    ("settings", "Instellingen"),
                    ("chats", "Berichten"),
                    ("channels", "Kanalen"),
                    ("dms", "Direct"),
                    ("mentions", "Vermeldingen"),
                    ("contacts", "Contacten"),
                    ("map", "Kaart"),
                    ("sec-display-lock", "SCHERM, VERGRENDELING & APPARAAT"),
                    ("profile-general", "Profiel & ID"),
                    ("sub-profile", "Naam, Sleutel, QR"),
                    ("radio-mesh", "Radio & Mesh"),
                    ("sub-radio", "LoRa, Routing, Signaal"),
                    ("contact-mgmt", "Contacten"),
                    ("sub-contacts", "Geblokkeerd, Favs, Geschiedenis"),
                    ("connections", "Verbindingen"),
                    ("display-theme", "Scherm & Thema"),
                    ("sub-display", "Helderheid, Tijd, Thema"),
                    ("lock-screen", "Vergrendeling"),
                    ("sub-lock", "PIN, 3s vasthouden"),
                    ("sound-keyboard", "Geluid & Toetsen"),
                    ("sub-sound", "Meldingen, Toetsenbordlicht"),
                    ("clock-time-lang", "Klok & Taal"),
                    ("sub-clock", "12u/24u, Zone, Taal"),
                    ("system", "Systeem"),
                    ("sub-system", "Geschiedenis, SD, Back-up, Reset"),
                    ("battery-device", "Batterij & Apparaat"),
                    ("sub-battery", "Besparing, SD, ESP32-S3-firmware"),
                    ("clock-format", "Tijdformaat"),
                    ("gnss-sync", "GNSS-sync"),
                    ("gnss-sync-sub", "Auto-sync via GPS"),
                    ("wifi-ntp-sub", "Sync via opgeslagen wifi"),
                    ("sync-now", "Nu synchroniseren"),
                    ("search-label", "Zoeken"),
                    ("set-label", "Instellen"),
                    ("auto-clock-sub", "Automatische klok actief"),
                    ("timezone", "Tijdzone"),
                    ("manual-time", "Handmatige tijd"),
                    ("sync-wifi-time", "Tijd via wifi syncen"),
                    ("language-label", "Taal"),
                    ("select-language", "Taal kiezen"),
                    ("quick-settings", "Snelle instellingen"),
                    ("type-message", "Bericht typen…"),
                    ("filter-all", "Alles"),
                    ("block-label", "Blokkeren"),
                    ("delete-label", "Verwijderen"),
                    ("unlock-hint", "Veeg omhoog of houd 3s vast"),
                ],
            ),
        ),
    ];

    for (file, pack) in &market_langs {
        let raw = lang_pack::encode(pack);
        let p = lang_dir.join(file);
        fs::write(&p, &raw).map_err(|e| format!("write {}: {e}", p.display()))?;
        println!("wrote market {} ({} bytes)", p.display(), raw.len());
    }

    let market_themes = [
        (
            "TERM.THE",
            ThemePack {
                name: "Terminal Green".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                card_gradient: Some(false),
                bg_mode: Some("Solid".into()),
                bg_deep: Some(0xFF050805),
                bg_mid: Some(0xFF0A120A),
                bg_solid: Some(0xFF050805),
                bg_top_bar: Some(0xFF081008),
                card_tint: Some(0xE00A140A),
                card_border: Some(0xFF22FF66),
                text_primary: Some(0xFF33FF77),
                text_secondary: Some(0xFF7CBF8A),
                text_muted: Some(0xFF4A7A55),
                accent: Some(0xFF22FF66),
                accent_soft: Some(0x3322FF66),
                ..ThemePack::default()
            },
        ),
        (
            "GALCYN.THE",
            ThemePack {
                name: "Galaxy Cyan".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                card_gradient: Some(true),
                bg_mode: Some("Gradient".into()),
                bg_deep: Some(0xFF050510),
                bg_grad_start: Some(0xFF0A1A2E),
                bg_grad_end: Some(0xFF1A0A28),
                card_tint: Some(0xCC0C1424),
                card_border: Some(0xFF66F0FF),
                text_primary: Some(0xFFE8F7FF),
                text_secondary: Some(0xFF9AD4E8),
                text_muted: Some(0xFF5A7A90),
                accent: Some(0xFF22D3EE),
                accent_soft: Some(0x3322D3EE),
                ..ThemePack::default()
            },
        ),
        (
            "GALPNK.THE",
            ThemePack {
                name: "Galaxy Pink".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                card_gradient: Some(true),
                bg_mode: Some("Gradient".into()),
                bg_deep: Some(0xFF0A0508),
                bg_grad_start: Some(0xFF2A0A18),
                bg_grad_end: Some(0xFF100508),
                card_tint: Some(0xCC1A0C14),
                card_border: Some(0xFFFF66B2),
                text_primary: Some(0xFFFFE8F2),
                text_secondary: Some(0xFFE8A0C0),
                text_muted: Some(0xFF906070),
                accent: Some(0xFFF472B6),
                accent_soft: Some(0x33F472B6),
                ..ThemePack::default()
            },
        ),
        (
            "GALVLT.THE",
            ThemePack {
                name: "Galaxy Violet".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                card_gradient: Some(true),
                bg_mode: Some("Gradient".into()),
                bg_deep: Some(0xFF080510),
                bg_grad_start: Some(0xFF1E0A3A),
                bg_grad_end: Some(0xFF0A0A28),
                card_tint: Some(0xCC140C24),
                card_border: Some(0xFFB794F6),
                text_primary: Some(0xFFF0E8FF),
                text_secondary: Some(0xFFC4B0E8),
                text_muted: Some(0xFF706090),
                accent: Some(0xFFA78BFA),
                accent_soft: Some(0x33A78BFA),
                ..ThemePack::default()
            },
        ),
        (
            "SAKURA.THE",
            ThemePack {
                name: "Sakura".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                card_gradient: Some(true),
                bg_mode: Some("Gradient".into()),
                bg_deep: Some(0xFF140A10),
                bg_grad_start: Some(0xFF2A1520),
                bg_grad_end: Some(0xFF100810),
                card_tint: Some(0xCC221018),
                card_border: Some(0xFFF9A8D4),
                text_primary: Some(0xFFFFF0F5),
                text_secondary: Some(0xFFE8B8C8),
                text_muted: Some(0xFF907080),
                accent: Some(0xFFEC4899),
                accent_soft: Some(0x33EC4899),
                ..ThemePack::default()
            },
        ),
        (
            "NEONJP.THE",
            ThemePack {
                name: "Neon Anime".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                card_gradient: Some(true),
                bg_mode: Some("Gradient".into()),
                bg_deep: Some(0xFF050818),
                bg_grad_start: Some(0xFF0A1030),
                bg_grad_end: Some(0xFF080410),
                card_tint: Some(0xCC0C1028),
                card_border: Some(0xFFFF2D95),
                text_primary: Some(0xFFF0F4FF),
                text_secondary: Some(0xFFA0B0D0),
                text_muted: Some(0xFF607090),
                accent: Some(0xFFFF2D95),
                accent_soft: Some(0x3322E0FF),
                ..ThemePack::default()
            },
        ),
        (
            "RADIO.THE",
            ThemePack {
                name: "Radio Comms".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                card_gradient: Some(false),
                bg_mode: Some("Solid".into()),
                bg_deep: Some(0xFF12140C),
                bg_solid: Some(0xFF12140C),
                bg_mid: Some(0xFF1A1E10),
                bg_top_bar: Some(0xFF181A0E),
                card_tint: Some(0xE01A1E12),
                card_border: Some(0xFFD4A017),
                text_primary: Some(0xFFE8E0C0),
                text_secondary: Some(0xFFB0A880),
                text_muted: Some(0xFF706850),
                accent: Some(0xFFF59E0B),
                accent_soft: Some(0x33F59E0B),
                ..ThemePack::default()
            },
        ),
        (
            "OPS.THE",
            ThemePack {
                name: "Night Ops".into(),
                author: "Metis".into(),
                light_mode: Some(false),
                high_contrast: Some(true),
                card_gradient: Some(false),
                bg_mode: Some("Solid".into()),
                bg_deep: Some(0xFF040604),
                bg_solid: Some(0xFF040604),
                bg_mid: Some(0xFF0A0C08),
                bg_top_bar: Some(0xFF060806),
                card_tint: Some(0xE0080C08),
                card_border: Some(0xFF3D5A3D),
                text_primary: Some(0xFFC8D0C0),
                text_secondary: Some(0xFF889080),
                text_muted: Some(0xFF556050),
                accent: Some(0xFF84CC16),
                accent_soft: Some(0x3384CC16),
                ..ThemePack::default()
            },
        ),
    ];

    for (file, pack) in &market_themes {
        let raw = theme_pack::encode(pack);
        let p = theme_dir.join(file);
        fs::write(&p, &raw).map_err(|e| format!("write {}: {e}", p.display()))?;
        println!("wrote market {} ({} bytes)", p.display(), raw.len());
    }

    Ok(())
}

fn build_sample_apps(args: &Args) -> Result<(), String> {
    use metis_mesh_core::mapp::{self, perm, MappManifest, RuntimeKind, CURRENT_OS_API};
    use metis_mesh_core::mapp_vm::{sys, ProgramBuilder};

    // Apps that use no API v7 syscalls stay installable on API v6 firmware.
    const SAMPLE_OS_API: u16 = 6;
    let out_dir = PathBuf::from(args.require("out")?);
    let apps_dir = out_dir.join("APPS");
    fs::create_dir_all(&apps_dir)
        .map_err(|e| format!("failed to create {}: {e}", apps_dir.display()))?;

    let signing_seed: Option<[u8; 32]> = if let Some((_, secret_path)) =
        args.values.iter().find(|(k, _)| k == "secret")
    {
        Some(read_secret(Path::new(secret_path))?)
    } else {
        None
    };

    // 1. Node Diagnostics (`NODEDIAG.MAP`) — live battery, radio, contacts, and GPS telemetry
    let mut diag = ProgramBuilder::new();
    diag.emit_section("NODE TELEMETRY");
    diag.push_str("Node");
    diag.sys_str(sys::NODE_NAME);
    diag.push_str("Key");
    diag.sys_str(sys::PUBKEY_SHORT);
    diag.emit_kpi();

    diag.push_str("Battery");
    diag.sys_i32(sys::BATTERY_PCT);
    diag.fmt_int("", "%");
    diag.push_str("Voltage");
    diag.sys_i32(sys::BATTERY_MV);
    diag.fmt_int("", " mV");
    diag.emit_kpi();

    diag.push_str("Last RSSI");
    diag.sys_i32(sys::LORA_RSSI);
    diag.fmt_int("", " dBm");
    diag.push_str("Contacts");
    diag.sys_i32(sys::CONTACTS_COUNT);
    diag.fmt_int("", "");
    diag.emit_kpi();

    diag.push_str("GNSS Satellites");
    diag.sys_i32(sys::GPS_SATS);
    diag.fmt_int("", " sats");
    diag.sys_i32(sys::GPS_HAS_FIX);
    diag.emit_badge();

    diag.push_str("Active LoRa Frequency");
    diag.sys_str(sys::LORA_FREQ);
    diag.emit_card();
    diag.halt();

    let diag_manifest = MappManifest {
        id: "node_diag".into(),
        name: "Node Diagnostics".into(),
        version: "1.0.0".into(),
        author: "Metis".into(),
        description: "Live battery, LoRa RSSI, contacts, and GNSS lock telemetry.".into(),
        icon: "signal".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::GPS | perm::RADIO_RX | perm::CONTACTS,
        min_os_api: SAMPLE_OS_API,
        signed: signing_seed.is_some(),
    };
    let diag_bytes = mapp::encode(&diag_manifest, &diag.finish(), signing_seed.as_ref())
        .map_err(|e| format!("encode node_diag: {e:?}"))?;
    let diag_path = apps_dir.join("NODEDIAG.MAP");
    fs::write(&diag_path, &diag_bytes)
        .map_err(|e| format!("write {}: {e}", diag_path.display()))?;
    println!("wrote {} ({} bytes)", diag_path.display(), diag_bytes.len());

    // 2. Mesh Beacon & Chime Tester (`PINGTOOL.MAP`) — interactive advert + speaker test
    let mut ping = ProgramBuilder::new();
    // Action 1: Send LoRa advert & increment counter reg[0]
    ping.load_event();
    ping.push_i32(1);
    ping.eq();
    let skip_adv = ping.jump_if_zero_placeholder();
    ping.load_reg(0);
    ping.push_i32(1);
    ping.add();
    ping.store_reg(0);
    ping.sys_act(sys::SEND_ADVERT);
    ping.patch_jump(skip_adv);

    // Action 2: Play speaker chime & increment counter reg[1]
    ping.load_event();
    ping.push_i32(2);
    ping.eq();
    let skip_chime = ping.jump_if_zero_placeholder();
    ping.load_reg(1);
    ping.push_i32(1);
    ping.add();
    ping.store_reg(1);
    ping.sys_act(sys::PLAY_CHIME);
    ping.patch_jump(skip_chime);

    ping.emit_section("FIELD BEACON & AUDIO");
    ping.push_str("Adverts Sent");
    ping.load_reg(0);
    ping.fmt_int("", "");
    ping.push_str("Chimes");
    ping.load_reg(1);
    ping.fmt_int("", "");
    ping.emit_kpi();

    ping.emit_button(1, "Broadcast Advert", "Transmit node presence over LoRa", true);
    ping.emit_button(2, "Test Speaker Chime", "Play MAX98357A notification tone", false);
    ping.halt();

    let ping_manifest = MappManifest {
        id: "beacon_tool".into(),
        name: "Beacon & Audio".into(),
        version: "1.0.0".into(),
        author: "Metis".into(),
        description: "Broadcast LoRa presence adverts and test speaker audio.".into(),
        icon: "advertise".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::RADIO_TX | perm::AUDIO,
        min_os_api: SAMPLE_OS_API,
        signed: signing_seed.is_some(),
    };
    let ping_bytes = mapp::encode(&ping_manifest, &ping.finish(), signing_seed.as_ref())
        .map_err(|e| format!("encode beacon_tool: {e:?}"))?;
    let ping_path = apps_dir.join("PINGTOOL.MAP");
    fs::write(&ping_path, &ping_bytes)
        .map_err(|e| format!("write {}: {e}", ping_path.display()))?;
    println!("wrote {} ({} bytes)", ping_path.display(), ping_bytes.len());

    // 3. GPS & Compass (`GPS.MAP`) — live GNSS skyplot radar, coordinates, altitude, speed & heading
    let mut gps = ProgramBuilder::new();
    gps.sys_str(sys::GPS_FIX_TYPE);
    gps.sys_str(sys::GPS_SKY_SUMMARY);
    gps.sys_str(sys::GPS_LAT_STR);
    gps.sys_str(sys::GPS_LON_STR);
    gps.sys_i32(sys::GPS_HAS_FIX);
    gps.emit_skyplot();

    gps.push_str("Altitude");
    gps.sys_str(sys::GPS_ALT_STR);
    gps.push_str("Speed");
    gps.sys_str(sys::GPS_SPEED_STR);
    gps.emit_kpi();

    gps.push_str("Heading");
    gps.sys_str(sys::GPS_HEADING_STR);
    gps.push_str("HDOP");
    gps.sys_str(sys::GPS_HDOP_STR);
    gps.emit_kpi();

    gps.push_str("Satellites");
    gps.sys_i32(sys::GPS_SATS);
    gps.fmt_int("", " sats");
    gps.push_str("Fix Status");
    gps.sys_str(sys::GPS_FIX_TYPE);
    gps.emit_kpi();

    gps.emit_button(0, "Refresh Now", "Live 1 Hz GNSS skyplot active", true);
    gps.halt();

    let gps_manifest = MappManifest {
        id: "gps".into(),
        name: "GPS & Skyplot".into(),
        version: "1.1.0".into(),
        author: "Metis".into(),
        description: "Live GNSS skyplot radar, coordinates, altitude, speed & heading.".into(),
        icon: "gps".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::GPS,
        min_os_api: SAMPLE_OS_API,
        signed: signing_seed.is_some(),
    };
    let gps_bytes = mapp::encode(&gps_manifest, &gps.finish(), signing_seed.as_ref())
        .map_err(|e| format!("encode gps: {e:?}"))?;
    let gps_path = apps_dir.join("GPS.MAP");
    fs::write(&gps_path, &gps_bytes)
        .map_err(|e| format!("write {}: {e}", gps_path.display()))?;
    println!("wrote {} ({} bytes)", gps_path.display(), gps_bytes.len());

    // 4. Spectrum (`SPECTRUM.MAP`) — swept SX1262 analyzer: live trace,
    // peak-hold waterfall, span modes; the firmware owns the sweep engine.
    let spec_manifest = MappManifest {
        id: "spectrum".into(),
        name: "Spectrum".into(),
        version: "1.4.0".into(),
        author: "Metis".into(),
        description: "Swept spectrum analyzer with waterfall; pauses the mesh while scanning.".into(),
        icon: "spectrum".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::RADIO_RX,
        min_os_api: SAMPLE_OS_API,
        signed: signing_seed.is_some(),
    };
    let spec_bytes = mapp::encode(&spec_manifest, &spectrum_payload(), signing_seed.as_ref())
        .map_err(|e| format!("encode spectrum: {e:?}"))?;
    let spec_path = apps_dir.join("SPECTRUM.MAP");
    fs::write(&spec_path, &spec_bytes)
        .map_err(|e| format!("write {}: {e}", spec_path.display()))?;
    println!("wrote {} ({} bytes)", spec_path.display(), spec_bytes.len());

    // 5. Contact Exchange (`XFER.MAP`) — BLE contact-card swap; the firmware keeps
    // the radio engine and this app is its screen (Receive/Send, peers, incoming).
    let xfer_manifest = MappManifest {
        id: "contact_exchange".into(),
        name: "Contact Exchange".into(),
        version: "1.0.0".into(),
        author: "Metis".into(),
        description: "Swap contact cards with nearby MetisMesh devices over Bluetooth LE.".into(),
        icon: "transfer".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::BLE,
        min_os_api: SAMPLE_OS_API,
        signed: signing_seed.is_some(),
    };
    let xfer_bytes = mapp::encode(&xfer_manifest, &contact_exchange_payload(), signing_seed.as_ref())
        .map_err(|e| format!("encode contact_exchange: {e:?}"))?;
    let xfer_path = apps_dir.join("XFER.MAP");
    fs::write(&xfer_path, &xfer_bytes)
        .map_err(|e| format!("write {}: {e}", xfer_path.display()))?;
    println!("wrote {} ({} bytes)", xfer_path.display(), xfer_bytes.len());

    // 6. Signal & Traffic (`SIGNAL.MAP`) — live RF metrics + session traffic
    // counters; the firmware keeps the counters and the Discover probe engine,
    // this app is its screen.
    let sig_manifest = MappManifest {
        id: "signal".into(),
        name: "Signal & Traffic".into(),
        version: "1.0.0".into(),
        author: "Metis".into(),
        description: "Live SNR/RSSI, flood/direct traffic counters, and repeater probing.".into(),
        icon: "signal".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::RADIO_RX | perm::RADIO_TX,
        min_os_api: SAMPLE_OS_API,
        signed: signing_seed.is_some(),
    };
    let sig_bytes = mapp::encode(&sig_manifest, &signal_payload(), signing_seed.as_ref())
        .map_err(|e| format!("encode signal: {e:?}"))?;
    let sig_path = apps_dir.join("SIGNAL.MAP");
    fs::write(&sig_path, &sig_bytes)
        .map_err(|e| format!("write {}: {e}", sig_path.display()))?;
    println!("wrote {} ({} bytes)", sig_path.display(), sig_bytes.len());

    // 7. Airtime (`AIR.MAP`) — duty-cycle / TX-RX budget dashboard; the firmware
    // keeps AirtimeTracker and this app is its screen (read-only KPIs + 60s graph).
    let air_manifest = MappManifest {
        id: "airtime".into(),
        name: "Airtime".into(),
        version: "1.0.0".into(),
        author: "Metis".into(),
        description: "Live LoRa duty-cycle, TX/RX split, budget headroom, and a 60s utilization graph.".into(),
        icon: "airtime".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::RADIO_RX,
        min_os_api: SAMPLE_OS_API,
        signed: signing_seed.is_some(),
    };
    let air_bytes = mapp::encode(&air_manifest, &airtime_payload(), signing_seed.as_ref())
        .map_err(|e| format!("encode airtime: {e:?}"))?;
    let air_path = apps_dir.join("AIR.MAP");
    fs::write(&air_path, &air_bytes)
        .map_err(|e| format!("write {}: {e}", air_path.display()))?;
    println!("wrote {} ({} bytes)", air_path.display(), air_bytes.len());

    // 8. Terminal (`TERM.MAP`) — host-shell console; firmware keeps
    // handle_terminal / admin.terminal_command. Bytecode is a no-op stub so
    // Market can launch the app id; MarketView mounts TerminalView instead.
    let term_manifest = MappManifest {
        id: "terminal".into(),
        name: "Terminal".into(),
        version: "1.0.0".into(),
        author: "Metis".into(),
        description: "Local companion CLI and remote repeater admin over the mesh.".into(),
        icon: "terminal".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::RADIO_TX,
        min_os_api: SAMPLE_OS_API,
        signed: signing_seed.is_some(),
    };
    let term_bytes = mapp::encode(&term_manifest, &terminal_payload(), signing_seed.as_ref())
        .map_err(|e| format!("encode terminal: {e:?}"))?;
    let term_path = apps_dir.join("TERM.MAP");
    fs::write(&term_path, &term_bytes)
        .map_err(|e| format!("write {}: {e}", term_path.display()))?;
    println!("wrote {} ({} bytes)", term_path.display(), term_bytes.len());

    // 9. Advertise (`ADV.MAP`) — host-shell Flood / Zero-Hop screen; firmware
    // keeps pending_advert + settings TLV. Stub so Market can launch the id.
    let adv_manifest = MappManifest {
        id: "advertise".into(),
        name: "Advertise".into(),
        version: "1.0.0".into(),
        author: "Metis".into(),
        description: "Flood and zero-hop node adverts with automatic advert settings.".into(),
        icon: "advertise".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::RADIO_TX,
        min_os_api: SAMPLE_OS_API,
        signed: signing_seed.is_some(),
    };
    let adv_bytes = mapp::encode(&adv_manifest, &advertise_payload(), signing_seed.as_ref())
        .map_err(|e| format!("encode advertise: {e:?}"))?;
    let adv_path = apps_dir.join("ADV.MAP");
    fs::write(&adv_path, &adv_bytes)
        .map_err(|e| format!("write {}: {e}", adv_path.display()))?;
    println!("wrote {} ({} bytes)", adv_path.display(), adv_bytes.len());

    // 10. Discover (`DISC.MAP`) — host-shell nearby node scanner; firmware keeps
    // NODE_DISCOVER_REQ/RESP + ContactStore Add/Favorite. Stub for Market launch.
    let disc_manifest = MappManifest {
        id: "discover".into(),
        name: "Discover".into(),
        version: "1.0.0".into(),
        author: "Metis".into(),
        description: "Scan nearby Direct and one-hop mesh nodes; add and favorite contacts.".into(),
        icon: "discover".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::RADIO_TX,
        min_os_api: SAMPLE_OS_API,
        signed: signing_seed.is_some(),
    };
    let disc_bytes = mapp::encode(&disc_manifest, &discover_payload(), signing_seed.as_ref())
        .map_err(|e| format!("encode discover: {e:?}"))?;
    let disc_path = apps_dir.join("DISC.MAP");
    fs::write(&disc_path, &disc_bytes)
        .map_err(|e| format!("write {}: {e}", disc_path.display()))?;
    println!("wrote {} ({} bytes)", disc_path.display(), disc_bytes.len());

    // 11. List Demo (`LISTDEMO.MAP`) — non-seeded API v2 smoke app (store + list + discover).
    let demo_manifest = MappManifest {
        id: "list_demo".into(),
        name: "List Demo".into(),
        version: "1.0.0".into(),
        author: "Metis".into(),
        description: "API v2 smoke: store put/get, Discover scan, EMIT_LIST.".into(),
        icon: "discover".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::STORAGE | perm::RADIO_RX | perm::RADIO_TX | perm::CONTACTS,
        min_os_api: SAMPLE_OS_API,
        signed: signing_seed.is_some(),
    };
    let demo_bytes = mapp::encode(
        &demo_manifest,
        &metis_mesh_core::mapp_vm::list_demo_bytecode(),
        signing_seed.as_ref(),
    )
    .map_err(|e| format!("encode list_demo: {e:?}"))?;
    let demo_path = apps_dir.join("LISTDEMO.MAP");
    fs::write(&demo_path, &demo_bytes)
        .map_err(|e| format!("write {}: {e}", demo_path.display()))?;
    println!("wrote {} ({} bytes)", demo_path.display(), demo_bytes.len());

    // 12. Wardrive (`WARD.MAP`) — Market-only Discover+GPS CSV logger (not seeded).
    let ward_manifest = MappManifest {
        id: "ward".into(),
        name: "Wardrive".into(),
        version: "1.1.0".into(),
        author: "Metis".into(),
        description: "Probe Discover while moving; log GPS + bilateral RF to SD CSV; Maps trail; consent HTTPS upload.".into(),
        icon: "discover".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::GPS
            | perm::RADIO_RX
            | perm::RADIO_TX
            | perm::STORAGE
            | perm::NETWORK,
        min_os_api: SAMPLE_OS_API,
        signed: signing_seed.is_some(),
    };
    let ward_bytes = mapp::encode(
        &ward_manifest,
        &metis_mesh_core::mapp_vm::wardrive_bytecode(),
        signing_seed.as_ref(),
    )
    .map_err(|e| format!("encode ward: {e:?}"))?;
    let ward_path = apps_dir.join("WARD.MAP");
    fs::write(&ward_path, &ward_bytes)
        .map_err(|e| format!("write {}: {e}", ward_path.display()))?;
    println!("wrote {} ({} bytes)", ward_path.display(), ward_bytes.len());

    // 13. File Xfer demo (`FXFER.MAP`) — API v2.3 BLE_XFER smoke (not seeded).
    let fxfer_manifest = MappManifest {
        id: "fxfer".into(),
        name: "File Xfer".into(),
        version: "1.0.0".into(),
        author: "Metis".into(),
        description: "Chunked BLE file send/recv to SD; host consent for incoming.".into(),
        icon: "transfer".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::BLE_XFER | perm::STORAGE,
        min_os_api: SAMPLE_OS_API,
        signed: signing_seed.is_some(),
    };
    let fxfer_bytes = mapp::encode(
        &fxfer_manifest,
        &metis_mesh_core::mapp_vm::fxfer_demo_bytecode(),
        signing_seed.as_ref(),
    )
    .map_err(|e| format!("encode fxfer: {e:?}"))?;
    let fxfer_path = apps_dir.join("FXFER.MAP");
    fs::write(&fxfer_path, &fxfer_bytes)
        .map_err(|e| format!("write {}: {e}", fxfer_path.display()))?;
    println!("wrote {} ({} bytes)", fxfer_path.display(), fxfer_bytes.len());

    // 14. RF Doctor (`RF.MAP`) — "receives but can't send" diagnostics: live
    // floor + graph, self-noise A/B, two-way repeater reach, one-tap fixes.
    // The firmware owns the engine; API v7 (`RFD_*` syscalls, `RADIO_CFG`).
    let rfd_manifest = MappManifest {
        id: "rf_doctor".into(),
        name: "RF Doctor".into(),
        version: "1.0.0".into(),
        author: "Metis".into(),
        description: "Find why messages arrive but sends fail: noise floor, self-noise, repeater reach, fixes.".into(),
        icon: "rf_doctor".into(),
        runtime: RuntimeKind::MetisBytecodeV1,
        permissions: perm::RADIO_RX | perm::RADIO_TX | perm::RADIO_CFG,
        min_os_api: CURRENT_OS_API,
        signed: signing_seed.is_some(),
    };
    let rfd_bytes = mapp::encode(&rfd_manifest, &rf_doctor_payload(), signing_seed.as_ref())
        .map_err(|e| format!("encode rf_doctor: {e:?}"))?;
    let rfd_path = apps_dir.join("RF.MAP");
    fs::write(&rfd_path, &rfd_bytes)
        .map_err(|e| format!("write {}: {e}", rfd_path.display()))?;
    println!("wrote {} ({} bytes)", rfd_path.display(), rfd_bytes.len());

    Ok(())
}

/// Thin Terminal stub. The real console/input UI is the Market host shell
/// (`TerminalView`); this program only needs to load so Market can set
/// `active-app-id == "terminal"`.
fn terminal_payload() -> Vec<u8> {
    use metis_mesh_core::mapp_vm::ProgramBuilder;

    let mut x = ProgramBuilder::new();
    x.emit_section("TERMINAL");
    x.push_str("Host Shell");
    x.push_str("Console UI is provided by the OS host.");
    x.emit_card();
    x.halt();
    x.finish()
}

/// Thin Advertise stub. Real UI is the Market host shell (`AdvertiseView`).
fn advertise_payload() -> Vec<u8> {
    use metis_mesh_core::mapp_vm::ProgramBuilder;

    let mut x = ProgramBuilder::new();
    x.emit_section("ADVERTISE");
    x.push_str("Host Shell");
    x.push_str("Advert UI is provided by the OS host.");
    x.emit_card();
    x.halt();
    x.finish()
}

/// Thin Discover stub. Real UI is the Market host shell (`DiscoverView`).
fn discover_payload() -> Vec<u8> {
    use metis_mesh_core::mapp_vm::ProgramBuilder;

    let mut x = ProgramBuilder::new();
    x.emit_section("DISCOVER");
    x.push_str("Host Shell");
    x.push_str("Discover UI is provided by the OS host.");
    x.emit_card();
    x.halt();
    x.finish()
}

/// Bytecode for the Airtime app. The firmware keeps `AirtimeTracker`; this
/// program is a read-only screen: Healthy/Busy badge, utilization KPIs, a
/// 60s line graph, RX/TX split card, and budget packet counts.
fn airtime_payload() -> Vec<u8> {
    use metis_mesh_core::mapp_vm::{sys, ProgramBuilder};

    let mut x = ProgramBuilder::new();

    x.push_str("Load");
    x.sys_str(sys::AIR_STATUS_STR);
    x.push_i32(1);
    x.sys_i32(sys::AIR_HIGH_LOAD);
    x.sub();
    x.emit_badge();

    x.emit_section("UTILIZATION");
    x.push_str("Average");
    x.sys_str(sys::AIR_AVG_STR);
    x.push_str("Peak");
    x.sys_str(sys::AIR_PEAK_STR);
    x.emit_kpi();
    x.push_str("TX");
    x.sys_str(sys::AIR_TX_STR);
    x.push_str("RX");
    x.sys_str(sys::AIR_RX_STR);
    x.emit_kpi();

    x.push_str("60s");
    x.sys_str(sys::AIR_GRAPH_PATH);
    x.push_str("25%");
    x.push_str("0%");
    x.emit_line_graph();

    x.emit_section("AIR SPLIT");
    x.push_str("RX / TX");
    x.sys_str(sys::AIR_SPLIT_STR);
    x.emit_card();

    x.emit_section("BUDGET");
    x.push_str("Remaining");
    x.sys_str(sys::AIR_BUDGET_STR);
    x.push_str("Errors");
    x.sys_str(sys::AIR_BUDGET_ERR_STR);
    x.emit_kpi();
    x.push_str("TX packets");
    x.sys_str(sys::AIR_BUDGET_TX_STR);
    x.push_str("RX packets");
    x.sys_str(sys::AIR_BUDGET_RX_STR);
    x.emit_kpi();

    x.halt();
    x.finish()
}

/// RF Doctor event ids (button `action_id`s).
mod rfd_ev {
    /// `1..=4` select the Live / Noise / Reach / Verdict tab.
    pub const TAB_VERDICT: i32 = 4;
    pub const SELFTEST: i32 = 10;
    pub const ABORT: i32 = 11;
    pub const PING: i32 = 12;
    /// `APPLY_BASE + fix` applies a fix code (`rf_diag::fix`).
    pub const APPLY_BASE: i32 = 20;
}

/// Pushes RF Doctor scalar `key`.
fn rfd_get(x: &mut metis_mesh_core::mapp_vm::ProgramBuilder, key: u16) {
    x.push_i32(i32::from(key));
    x.sys_i32(metis_mesh_core::mapp_vm::sys::RFD_I32_AT);
}

/// Pushes RF Doctor row `field` at the index held in `reg`.
fn rfd_get_at(x: &mut metis_mesh_core::mapp_vm::ProgramBuilder, field: i32, reg: u8) {
    x.push_i32(field << 16);
    x.load_reg(reg);
    x.add();
    x.sys_i32(metis_mesh_core::mapp_vm::sys::RFD_I32_AT);
}

/// Pushes Discover row `field` (`sys` = `DISC_I32_AT` / `DISC_STR_AT`) at the index in `reg`.
fn disc_at(x: &mut metis_mesh_core::mapp_vm::ProgramBuilder, sys_id: u8, field: i32, reg: u8, is_str: bool) {
    x.push_i32(field << 16);
    x.load_reg(reg);
    x.add();
    if is_str {
        x.sys_str_at(sys_id);
    } else {
        x.sys_i32(sys_id);
    }
}

/// `[v] -> [str]`: "--" for `rf_diag::NO_VALUE`, else `prefix v suffix`
/// (with a leading `+` for positive values when `signed`).
fn rfd_fmt(x: &mut metis_mesh_core::mapp_vm::ProgramBuilder, prefix: &str, suffix: &str, signed: bool) {
    x.dup();
    x.push_i32(metis_mesh_core::rf_diag::NO_VALUE);
    x.eq();
    let have = x.jump_if_zero_placeholder();
    x.pop();
    x.push_str("--");
    let done = x.jump_placeholder();
    x.patch_jump(have);
    if signed {
        x.dup();
        x.push_i32(0);
        x.gt();
        let not_pos = x.jump_if_zero_placeholder();
        x.fmt_int(&format!("{prefix}+"), suffix);
        let done2 = x.jump_placeholder();
        x.patch_jump(not_pos);
        x.fmt_int(prefix, suffix);
        x.patch_jump(done2);
    } else {
        x.fmt_int(prefix, suffix);
    }
    x.patch_jump(done);
}

/// `[selector] -> [..]`: runs the body of the first matching case, else `default`.
#[allow(clippy::type_complexity)]
fn rfd_switch(
    x: &mut metis_mesh_core::mapp_vm::ProgramBuilder,
    cases: &[(i32, &dyn Fn(&mut metis_mesh_core::mapp_vm::ProgramBuilder))],
    default: &dyn Fn(&mut metis_mesh_core::mapp_vm::ProgramBuilder),
) {
    let mut ends = Vec::with_capacity(cases.len());
    for (k, body) in cases {
        x.dup();
        x.push_i32(*k);
        x.eq();
        let next = x.jump_if_zero_placeholder();
        x.pop();
        body(x);
        ends.push(x.jump_placeholder());
        x.patch_jump(next);
    }
    x.pop();
    default(x);
    for e in ends {
        x.patch_jump(e);
    }
}

/// Guard: skips to the returned patch point unless scalar `key == value`.
fn rfd_if_eq(x: &mut metis_mesh_core::mapp_vm::ProgramBuilder, key: u16, value: i32) -> usize {
    rfd_get(x, key);
    x.push_i32(value);
    x.eq();
    x.jump_if_zero_placeholder()
}

/// Bytecode for RF Doctor (API v7). The firmware owns the sampling engine,
/// the self-noise switching, and the fixes; this program renders numbers and
/// compact codes from `RFD_I32_AT` and owns every user-facing string.
/// Tabs (reg 0): Live floor + graph, Noise (self-noise A/B test), Reach
/// (Discover-based two-way repeater check), Verdict (findings + one-tap fixes).
fn rf_doctor_payload() -> Vec<u8> {
    use metis_mesh_core::mapp_vm::{sys, ProgramBuilder};
    use metis_mesh_core::rf_diag::{code, field, fix, key, test_state, NO_VALUE};

    const TAB: u8 = 0;
    const I: u8 = 1;
    let mut x = ProgramBuilder::new();

    // ---- events ----------------------------------------------------------
    for t in 1..=4 {
        x.load_event();
        x.push_i32(t);
        x.eq();
        let skip = x.jump_if_zero_placeholder();
        x.push_i32(t - 1);
        x.store_reg(TAB);
        x.patch_jump(skip);
    }
    for (ev, act, tab) in [
        (rfd_ev::SELFTEST, sys::RFD_SELFTEST, Some(1)),
        (rfd_ev::ABORT, sys::RFD_ABORT, None),
    ] {
        x.load_event();
        x.push_i32(ev);
        x.eq();
        let skip = x.jump_if_zero_placeholder();
        x.sys_act(act);
        if let Some(t) = tab {
            x.push_i32(t);
            x.store_reg(TAB);
        }
        x.patch_jump(skip);
    }
    x.load_event();
    x.push_i32(rfd_ev::PING);
    x.eq();
    let skip = x.jump_if_zero_placeholder();
    x.push_i32(1);
    x.sys_act_at(sys::DISC_SET_FILTER);
    x.sys_act(sys::DISC_SCAN_NOW);
    x.push_i32(2);
    x.store_reg(TAB);
    x.patch_jump(skip);
    // APPLY_BASE < ev < APPLY_BASE + 8 => apply fix (ev - APPLY_BASE).
    x.load_event();
    x.push_i32(rfd_ev::APPLY_BASE);
    x.gt();
    let skip_lo = x.jump_if_zero_placeholder();
    x.load_event();
    x.push_i32(rfd_ev::APPLY_BASE + 8);
    x.lt();
    let skip_hi = x.jump_if_zero_placeholder();
    x.load_event();
    x.push_i32(rfd_ev::APPLY_BASE);
    x.sub();
    x.sys_act_at(sys::RFD_APPLY);
    x.patch_jump(skip_hi);
    x.patch_jump(skip_lo);

    // ---- header: tabs + dead-radio banner --------------------------------
    for t in 0..4 {
        x.load_reg(TAB);
        x.push_i32(t);
        x.eq();
    }
    x.emit_button_row(&[(1, "Live"), (2, "Noise"), (3, "Reach"), (4, "Verdict")]);
    let ok = rfd_if_eq(&mut x, key::RADIO_OK, 0);
    x.emit_banner(rfd_ev::TAB_VERDICT, "Radio not responding", "Details", true);
    x.patch_jump(ok);

    // ---- Live ------------------------------------------------------------
    x.load_reg(TAB);
    x.push_i32(0);
    x.eq();
    let not_live = x.jump_if_zero_placeholder();
    x.push_str("Noise floor");
    rfd_get(&mut x, key::FLOOR);
    rfd_fmt(&mut x, "", " dBm", false);
    x.push_str("Quiet baseline");
    rfd_get(&mut x, key::EXPECTED);
    x.fmt_int("", " dBm");
    x.emit_kpi();
    x.push_str("Above baseline");
    rfd_get(&mut x, key::RISE);
    rfd_fmt(&mut x, "", " dB", true);
    x.push_str("Channel busy");
    rfd_get(&mut x, key::BUSY);
    x.fmt_int("", "%");
    x.emit_kpi();
    x.push_str("Noise floor · 60 s");
    x.sys_str(sys::RFD_GRAPH_PATH);
    rfd_get(&mut x, key::GRAPH_HI);
    x.fmt_int("", " dBm");
    rfd_get(&mut x, key::GRAPH_LO);
    x.fmt_int("", " dBm");
    x.emit_line_graph();
    x.push_str("Loudest");
    rfd_get(&mut x, key::PEAK);
    rfd_fmt(&mut x, "", " dBm", false);
    x.push_str("Hears down to");
    rfd_get(&mut x, key::SENS);
    rfd_fmt(&mut x, "", " dBm", false);
    x.emit_kpi();
    x.push_str("Sends held");
    rfd_get(&mut x, key::LBT_DEFERS);
    x.fmt_int("", "");
    x.push_str("Held for");
    rfd_get(&mut x, key::LBT_WAIT_MS);
    x.fmt_int("", " ms");
    x.emit_kpi();
    rfd_get(&mut x, key::SECS);
    x.push_i32(5);
    x.lt();
    let settled = x.jump_if_zero_placeholder();
    x.push_str("Measuring…");
    x.push_str("Hold still for a few seconds while the floor settles.");
    x.emit_card();
    let after_hint = x.jump_placeholder();
    x.patch_jump(settled);
    x.push_str("What this means");
    x.push_str("The floor is what your radio hears when nobody talks. Every dB above the baseline costs range; sends are held while the channel is busy.");
    x.emit_card();
    x.patch_jump(after_hint);
    x.patch_jump(not_live);

    // ---- Noise (self-noise A/B) ------------------------------------------
    x.load_reg(TAB);
    x.push_i32(1);
    x.eq();
    let not_noise = x.jump_if_zero_placeholder();
    x.push_str("Self-noise test");
    x.push_str("Switches the screen light, keyboard light, Wi-Fi, Bluetooth and GPS off one at a time for about 2 s and measures each. Settings are not changed.");
    x.emit_card();
    let not_running = rfd_if_eq(&mut x, key::TEST_STATE, test_state::RUNNING);
    rfd_get(&mut x, key::TEST_PCT);
    x.emit_progress("Testing…", "Keep the device still");
    x.emit_button(rfd_ev::ABORT, "Stop test", "Everything is switched back on", false);
    let after_run = x.jump_placeholder();
    x.patch_jump(not_running);
    x.emit_button(rfd_ev::SELFTEST, "Run self-noise test", "Takes about 15 seconds", true);
    x.patch_jump(after_run);
    let not_aborted = rfd_if_eq(&mut x, key::TEST_STATE, test_state::ABORTED);
    x.push_str("Test stopped");
    x.push_str("Everything was switched back on. Run it again for complete results.");
    x.emit_card();
    x.patch_jump(not_aborted);
    // Result rows: source, delta, rating.
    x.push_i32(0);
    x.store_reg(I);
    let loop_top = x.pc();
    x.load_reg(I);
    rfd_get(&mut x, key::NOISE_COUNT);
    x.lt();
    let loop_end = x.jump_if_zero_placeholder();
    rfd_get_at(&mut x, field::NOISE_SOURCE, I);
    rfd_switch(
        &mut x,
        &[
            (1, &|x| x.push_str("Screen light")),
            (2, &|x| x.push_str("Wi-Fi")),
            (3, &|x| x.push_str("Bluetooth")),
            (4, &|x| x.push_str("GPS")),
            (5, &|x| x.push_str("Keyboard light")),
        ],
        &|x| x.push_str("Other"),
    );
    rfd_get_at(&mut x, field::NOISE_DELTA, I);
    rfd_fmt(&mut x, "Adds ", " dB", true);
    rfd_get_at(&mut x, field::NOISE_DELTA, I);
    x.dup();
    x.push_i32(NO_VALUE);
    x.eq();
    let measured = x.jump_if_zero_placeholder();
    x.pop();
    x.push_str("No data");
    x.emit_list_row_dyn(0, false);
    let next_row = x.jump_placeholder();
    x.patch_jump(measured);
    x.push_i32(5);
    x.lt();
    let noisy = x.jump_if_zero_placeholder();
    x.push_str("OK");
    x.emit_list_row_dyn(0, false);
    let next_row2 = x.jump_placeholder();
    x.patch_jump(noisy);
    x.push_str("Noisy");
    x.emit_list_row_dyn(0, true);
    x.patch_jump(next_row);
    x.patch_jump(next_row2);
    x.load_reg(I);
    x.push_i32(1);
    x.add();
    x.store_reg(I);
    x.jump_to(loop_top);
    x.patch_jump(loop_end);
    rfd_get(&mut x, key::NOISE_COUNT);
    let no_rows = x.jump_if_zero_placeholder();
    x.emit_list("Results");
    x.patch_jump(no_rows);
    x.push_str("USB power");
    rfd_get(&mut x, key::CHARGING);
    rfd_switch(&mut x, &[(1, &|x| x.push_str("Plugged in"))], &|x| x.push_str("Battery"));
    x.push_str("Charger noise");
    rfd_get(&mut x, key::CHARGER_DELTA);
    rfd_fmt(&mut x, "", " dB", true);
    x.emit_kpi();
    let have_charger = rfd_if_eq(&mut x, key::CHARGER_DELTA, NO_VALUE);
    x.push_str("Charger check");
    x.push_str("Leave this tab open about 15 s on battery and 15 s plugged in to compare.");
    x.emit_card();
    x.patch_jump(have_charger);
    x.patch_jump(not_noise);

    // ---- Reach (two-way repeater check) ----------------------------------
    x.load_reg(TAB);
    x.push_i32(2);
    x.eq();
    let not_reach = x.jump_if_zero_placeholder();
    x.push_str("Can repeaters hear you?");
    x.push_str("Pings nearby repeaters. Each reply says how well it heard you, so a one-way link shows up as a gap.");
    x.emit_card();
    x.sys_i32(sys::DISC_SCANNING);
    let idle = x.jump_if_zero_placeholder();
    x.push_str("Pinging repeaters…");
    x.sys_i32(sys::DISC_SECS_LEFT);
    x.fmt_int("Listening for replies · ", " s");
    x.emit_card();
    let after_ping = x.jump_placeholder();
    x.patch_jump(idle);
    x.emit_button(rfd_ev::PING, "Ping repeaters", "Sends one Discover request", true);
    x.patch_jump(after_ping);
    let not_done = rfd_if_eq(&mut x, key::REACH_STATE, 2);
    x.push_str("Replies");
    rfd_get(&mut x, key::REACH_REPLIES);
    x.fmt_int("", "");
    x.push_str("They hear you");
    rfd_get(&mut x, key::REACH_GAP);
    x.dup();
    x.push_i32(NO_VALUE);
    x.eq();
    let real_gap = x.jump_if_zero_placeholder();
    x.pop();
    x.push_str("--");
    let gap_done = x.jump_placeholder();
    x.patch_jump(real_gap);
    x.push_i32(10);
    x.div();
    // Positive gap = they hear us worse than we hear them.
    x.dup();
    x.push_i32(0);
    x.gt();
    let even = x.jump_if_zero_placeholder();
    x.fmt_int("", " dB worse");
    let gap_done2 = x.jump_placeholder();
    x.patch_jump(even);
    x.pop();
    x.push_str("As well as you hear them");
    x.patch_jump(gap_done);
    x.patch_jump(gap_done2);
    x.emit_kpi();
    let some = rfd_if_eq(&mut x, key::REACH_REPLIES, 0);
    x.push_str("No repeater answered");
    x.push_str("Nobody heard your ping. See Verdict for what to try.");
    x.emit_card();
    x.patch_jump(some);
    x.patch_jump(not_done);
    // Repeater rows (Discover results, repeaters only).
    x.push_i32(0);
    x.store_reg(I);
    let loop_top = x.pc();
    x.load_reg(I);
    x.sys_i32(sys::DISC_COUNT);
    x.lt();
    let loop_end = x.jump_if_zero_placeholder();
    x.load_reg(I);
    x.push_i32(8);
    x.lt();
    let loop_cap = x.jump_if_zero_placeholder();
    disc_at(&mut x, sys::DISC_I32_AT, 2, I, false);
    x.push_i32(1);
    x.eq();
    let not_rep = x.jump_if_zero_placeholder();
    disc_at(&mut x, sys::DISC_STR_AT, 0, I, true);
    disc_at(&mut x, sys::DISC_I32_AT, 5, I, false);
    x.dup();
    x.push_i32(0);
    x.eq();
    let replied = x.jump_if_zero_placeholder();
    x.pop();
    x.push_str("No reply · heard advert only");
    let sec_done = x.jump_placeholder();
    x.patch_jump(replied);
    x.push_i32(10);
    x.div();
    x.fmt_int("Hears you ", " dB · ");
    disc_at(&mut x, sys::DISC_I32_AT, 1, I, false);
    x.push_i32(10);
    x.div();
    x.fmt_int("you hear it ", " dB");
    x.str_cat();
    x.patch_jump(sec_done);
    disc_at(&mut x, sys::DISC_I32_AT, 0, I, false);
    x.fmt_int("", " dBm");
    x.emit_list_row_dyn(0, false);
    x.patch_jump(not_rep);
    x.load_reg(I);
    x.push_i32(1);
    x.add();
    x.store_reg(I);
    x.jump_to(loop_top);
    x.patch_jump(loop_cap);
    x.patch_jump(loop_end);
    x.sys_i32(sys::DISC_COUNT);
    let no_disc = x.jump_if_zero_placeholder();
    x.emit_list("Repeaters (SNR)");
    x.patch_jump(no_disc);
    x.patch_jump(not_reach);

    // ---- Verdict ---------------------------------------------------------
    x.load_reg(TAB);
    x.push_i32(3);
    x.eq();
    let not_verdict = x.jump_if_zero_placeholder();
    x.push_str("Health");
    rfd_get(&mut x, key::HEALTH);
    rfd_switch(
        &mut x,
        &[(0, &|x| x.push_str("Looks good")), (1, &|x| x.push_str("Needs attention"))],
        &|x| x.push_str("Problem found"),
    );
    rfd_get(&mut x, key::HEALTH);
    x.push_i32(0);
    x.eq();
    x.emit_badge();
    let has_findings = rfd_if_eq(&mut x, key::FINDING_COUNT, 0);
    x.push_str("No problems found");
    x.push_str("Nothing here explains failed sends. Run Noise and Reach for a full check.");
    x.emit_card();
    x.patch_jump(has_findings);
    x.push_i32(0);
    x.store_reg(I);
    let loop_top = x.pc();
    x.load_reg(I);
    rfd_get(&mut x, key::FINDING_COUNT);
    x.lt();
    let loop_end = x.jump_if_zero_placeholder();
    rfd_get_at(&mut x, field::FINDING_CODE, I);
    let with_value = |pre: &'static str, suf: &'static str, body: &'static str| {
        move |x: &mut ProgramBuilder| {
            rfd_get_at(x, field::FINDING_VALUE, I);
            x.fmt_int(pre, suf);
            x.push_str(body);
        }
    };
    let plain = |title: &'static str, body: &'static str| {
        move |x: &mut ProgramBuilder| {
            x.push_str(title);
            x.push_str(body);
        }
    };
    let dead = plain("Radio not responding", "The LoRa chip stopped answering. Reboot; if it keeps happening, reseat the antenna and check the radio.");
    let no_reply = plain("No repeater heard you", "Nearby repeaters did not answer your ping. Raise TX power, move higher or outdoors, or check the antenna.");
    let asym = with_value("They hear you ", " dB worse", "You hear repeaters better than they hear you, so messages arrive but sends fail. More TX power or a better antenna helps.");
    let weak = with_value("Weak link: ", " dB margin", "Your best repeater barely decodes you. A sturdier coding rate (4/8) or more TX power helps.");
    let busy = with_value("Busy channel: ", "%", "The channel is often in use, so sends wait or collide. Keep messages short and retry at quieter times.");
    let interf = with_value("Noise +", " dB above baseline", "Something nearby raises the noise. Move away from chargers, PCs, LED lights and routers, or try outdoors.");
    let region = plain("Preset differs from GPS region", "Your radio preset does not match where GPS says you are, so you may be on a different mesh.");
    let s_bl = with_value("Screen light adds +", " dB", "The display backlight raises your own noise. Lower the brightness while sending.");
    let s_wifi = with_value("Wi-Fi adds +", " dB", "Wi-Fi raises your own noise floor. Turn it off when you are not using it.");
    let s_bt = with_value("Bluetooth adds +", " dB", "Bluetooth raises your own noise floor. Turn it off unless a phone is paired.");
    let s_gps = with_value("GPS adds +", " dB", "The GPS receiver raises your own noise floor. Turn it off if you do not need position.");
    let s_kb = with_value("Keyboard light adds +", " dB", "The keyboard backlight raises your own noise floor.");
    let s_chg = with_value("Charger adds +", " dB", "Your USB charger is noisy. Unplug it or use a better charger while on the mesh.");
    rfd_switch(
        &mut x,
        &[
            (i32::from(code::RADIO_DEAD), &dead),
            (i32::from(code::NO_REPLY), &no_reply),
            (i32::from(code::ASYMMETRIC), &asym),
            (i32::from(code::WEAK_LINK), &weak),
            (i32::from(code::CONGESTED), &busy),
            (i32::from(code::INTERFERER), &interf),
            (i32::from(code::REGION), &region),
            (i32::from(code::SELF_BACKLIGHT), &s_bl),
            (i32::from(code::SELF_WIFI), &s_wifi),
            (i32::from(code::SELF_BT), &s_bt),
            (i32::from(code::SELF_GPS), &s_gps),
            (i32::from(code::SELF_KBLIGHT), &s_kb),
            (i32::from(code::SELF_CHARGER), &s_chg),
        ],
        &plain("Check", "Update RF Doctor to explain this finding."),
    );
    x.emit_card();
    rfd_get_at(&mut x, field::FINDING_FIX, I);
    let no_fix = x.jump_if_zero_placeholder();
    rfd_get_at(&mut x, field::FINDING_FIX, I);
    rfd_switch(
        &mut x,
        &[
            (i32::from(fix::TX_MAX), &|x| x.push_str("Raise TX power to max")),
            (i32::from(fix::WIFI_OFF), &|x| x.push_str("Turn Wi-Fi off")),
            (i32::from(fix::BT_OFF), &|x| x.push_str("Turn Bluetooth off")),
            (i32::from(fix::GPS_OFF), &|x| x.push_str("Turn GPS off")),
            (i32::from(fix::KBLIGHT_OFF), &|x| x.push_str("Turn keyboard light off")),
            (i32::from(fix::REGION_PRESET), &|x| x.push_str("Use the GPS region preset")),
            (i32::from(fix::CR_4_8), &|x| x.push_str("Use coding rate 4/8")),
        ],
        &|x| x.push_str("Apply fix"),
    );
    x.push_str("Applies now and saves to Settings");
    rfd_get_at(&mut x, field::FINDING_FIX, I);
    x.push_i32(rfd_ev::APPLY_BASE);
    x.add();
    x.emit_button_dyn(true);
    x.patch_jump(no_fix);
    x.load_reg(I);
    x.push_i32(1);
    x.add();
    x.store_reg(I);
    x.jump_to(loop_top);
    x.patch_jump(loop_end);
    let tested = rfd_if_eq(&mut x, key::TEST_STATE, test_state::IDLE);
    x.emit_button(rfd_ev::SELFTEST, "Run self-noise test", "Finds noise your own device makes", false);
    x.patch_jump(tested);
    let pinged = rfd_if_eq(&mut x, key::REACH_STATE, 0);
    x.emit_button(rfd_ev::PING, "Ping repeaters", "Checks whether repeaters hear you", false);
    x.patch_jump(pinged);
    x.patch_jump(not_verdict);

    x.halt();
    x.finish()
}

/// Bytecode for the Spectrum app. The firmware borrows the SX1262 and runs
/// the swept-tuned scan (96 bins, peak-hold, waterfall); this program only
/// renders host state and forwards taps: action 1 = Start/Stop scan,
/// 10..13 = span width (Full, +/-2M, 125k, 250k), 20/21 = Chan/Band view.
/// Layout: one chip row, a thin scan banner, the sweep trace, the waterfall
/// directly under it, then KPI cards.
fn spectrum_payload() -> Vec<u8> {
    use metis_mesh_core::mapp_vm::{sys, ProgramBuilder};

    let mut x = ProgramBuilder::new();
    let mut to_render: Vec<usize> = Vec::new();

    // ---- Event dispatch ---------------------------------------------------
    // Event 1: Start/Stop scan toggle.
    x.load_event();
    x.push_i32(1);
    x.eq();
    let skip = x.jump_if_zero_placeholder();
    x.sys_act(sys::SPEC_SCAN);
    to_render.push(x.jump_placeholder());
    x.patch_jump(skip);

    // Events 10..13: span widths.
    for w in 0..4i32 {
        x.load_event();
        x.push_i32(10 + w);
        x.eq();
        let skip = x.jump_if_zero_placeholder();
        x.push_i32(w);
        x.sys_act_at(sys::SPEC_SET_WIDTH);
        to_render.push(x.jump_placeholder());
        x.patch_jump(skip);
    }

    // Events 20/21: Channel / Band view (exactly one is always active).
    for v in 0..2i32 {
        x.load_event();
        x.push_i32(20 + v);
        x.eq();
        let skip = x.jump_if_zero_placeholder();
        x.push_i32(v);
        x.sys_act_at(sys::SPEC_SET_VIEW);
        to_render.push(x.jump_placeholder());
        x.patch_jump(skip);
    }

    // ---- Render -----------------------------------------------------------
    for patch in to_render {
        x.patch_jump(patch);
    }

    // One chip row: span widths, then Chan / Band (accent = active choice).
    for w in 0..4i32 {
        x.sys_i32(sys::SPEC_WIDTH);
        x.push_i32(w);
        x.eq();
    }
    for v in 0..2i32 {
        x.sys_i32(sys::SPEC_VIEW);
        x.push_i32(v);
        x.eq();
    }
    x.emit_button_row(&[
        (10, "Full"),
        (11, "+/-2M"),
        (12, "125k"),
        (13, "250k"),
        (20, "Chan"),
        (21, "Band"),
    ]);

    // Thin scan banner: status on the left, a small Stop/Start button on the right.
    x.sys_i32(sys::SPEC_SCANNING);
    let stopped = x.jump_if_zero_placeholder();
    x.emit_banner(1, "Mesh paused while scanning", "Stop", true);
    let after = x.jump_placeholder();
    x.patch_jump(stopped);
    x.emit_banner(1, "Mesh live", "Start", false);
    x.patch_jump(after);

    // Latest sweep as a polyline (host-rendered image under the hood).
    x.push_str("Sweep Trace (dBm)");
    x.sys_str(sys::LORA_SPECTRUM_PATH);
    x.push_str("-60");
    x.push_str("-120");
    x.emit_line_graph();

    // Rolling waterfall raster with frequency axis labels.
    x.push_str("Waterfall — newest at top");
    x.sys_str(sys::SPEC_AXIS_L);
    x.sys_str(sys::SPEC_AXIS_C);
    x.sys_str(sys::SPEC_AXIS_R);
    x.emit_waterfall();

    x.push_str("Peak");
    x.sys_i32(sys::LORA_PEAK_DBM);
    x.fmt_int("", " dBm");
    x.push_str("Noise Floor");
    x.sys_i32(sys::LORA_NOISE_FLOOR_DBM);
    x.fmt_int("", " dBm");
    x.emit_kpi();

    x.push_str("Channel Busy");
    x.sys_i32(sys::LORA_BUSY_PCT);
    x.fmt_int("", "%");
    x.push_str("RBW");
    x.push_str("62.5 kHz");
    x.emit_kpi();

    // Status card: engine state + strongest-bin readout.
    x.sys_str(sys::SPEC_STATUS);
    x.sys_str(sys::SPEC_PEAK_STR);
    x.emit_card();

    x.push_str("Active LoRa Preset");
    x.sys_str(sys::LORA_PRESET);
    x.emit_card();

    x.halt();
    x.finish()
}

/// Bytecode for the Signal & Traffic app. The firmware keeps the RF counters
/// and the Discover probe engine; this program only renders live metrics and
/// forwards taps: action 1 = Probe Now, 2 = Auto-Discover toggle,
/// 10/11/12/13 = poll interval 1/5/15/30 min. The host is the source of truth
/// for every value (Settings-backed), so the program itself is stateless.
fn signal_payload() -> Vec<u8> {
    use metis_mesh_core::mapp_vm::{sys, ProgramBuilder};

    let mut x = ProgramBuilder::new();
    let mut to_render: Vec<usize> = Vec::new();

    // ---- Event dispatch ---------------------------------------------------
    // Event 1: Probe Now.
    x.load_event();
    x.push_i32(1);
    x.eq();
    let skip = x.jump_if_zero_placeholder();
    x.sys_act(sys::SIG_PROBE);
    to_render.push(x.jump_placeholder());
    x.patch_jump(skip);

    // Event 2: Auto-Discover toggle (flip the host's current value).
    x.load_event();
    x.push_i32(2);
    x.eq();
    let skip = x.jump_if_zero_placeholder();
    x.push_i32(1);
    x.sys_i32(sys::SIG_AUTO_DISCOVER);
    x.sub();
    x.sys_act_at(sys::SIG_SET_AUTO);
    to_render.push(x.jump_placeholder());
    x.patch_jump(skip);

    // Events 10..13: poll interval 1 / 5 / 15 / 30 minutes.
    for (event, mins) in [(10, 1), (11, 5), (12, 15), (13, 30)] {
        x.load_event();
        x.push_i32(event);
        x.eq();
        let skip = x.jump_if_zero_placeholder();
        x.push_i32(mins);
        x.sys_act_at(sys::SIG_SET_POLL);
        to_render.push(x.jump_placeholder());
        x.patch_jump(skip);
    }

    // ---- Render -----------------------------------------------------------
    for patch in to_render {
        x.patch_jump(patch);
    }

    x.emit_section("SIGNAL");
    x.push_str("SNR");
    x.sys_str(sys::SIG_SNR_STR);
    x.push_str("Bars");
    x.sys_i32(sys::SIG_BARS);
    x.fmt_int("", " / 5");
    x.emit_kpi();
    x.push_str("RSSI");
    x.sys_i32(sys::LORA_RSSI);
    x.fmt_int("", " dBm");
    x.push_str("Heard");
    x.sys_i32(sys::SIG_HEARD);
    x.fmt_int("", "");
    x.emit_kpi();

    x.emit_section("TRAFFIC");
    x.push_str("Sent Flood");
    x.sys_i32(sys::SIG_SENT_FLOOD);
    x.fmt_int("", "");
    x.push_str("Sent Direct");
    x.sys_i32(sys::SIG_SENT_DIRECT);
    x.fmt_int("", "");
    x.emit_kpi();
    x.push_str("Recv Flood");
    x.sys_i32(sys::SIG_RECV_FLOOD);
    x.fmt_int("", "");
    x.push_str("Recv Direct");
    x.sys_i32(sys::SIG_RECV_DIRECT);
    x.fmt_int("", "");
    x.emit_kpi();

    x.emit_section("SIGNAL PROBE");
    x.sys_i32(sys::SIG_AUTO_DISCOVER);
    x.emit_toggle(2, "Auto-Discover", "Ping nearby repeaters for live RF");
    x.push_str("Poll Interval");
    x.push_str("How often Auto-Discover probes when it is on");
    x.emit_card();
    for (event, mins, label) in
        [(10, 1, "1 min"), (11, 5, "5 min"), (12, 15, "15 min"), (13, 30, "30 min")]
    {
        x.sys_i32(sys::SIG_POLL_MINS);
        x.push_i32(mins);
        x.eq();
        let plain = x.jump_if_zero_placeholder();
        x.emit_button(event, label, "", true);
        let after = x.jump_placeholder();
        x.patch_jump(plain);
        x.emit_button(event, label, "", false);
        x.patch_jump(after);
    }
    x.emit_button(1, "📡 Probe Now", "Ping nearby repeaters once", true);
    x.halt();
    x.finish()
}

/// Bytecode for the Contact Exchange app. The host (firmware) owns the BLE
/// exchange engine; this program only renders its state and forwards taps:
/// action 1/2 = Receive/Send mode, 3 = Scan, 4 = Enable Bluetooth,
/// 5/6 = Save/Decline an incoming card, 100+i = Exchange with peer `i`.
/// Register 0 holds the mode (0 = Receive, 1 = Send), register 1 is the peer cursor.
fn contact_exchange_payload() -> Vec<u8> {
    use metis_mesh_core::mapp_vm::{sys, ProgramBuilder};

    let mut x = ProgramBuilder::new();
    let mut to_render: Vec<usize> = Vec::new();

    // ---- Event dispatch -------------------------------------------------
    // Event 1: Receive mode.
    x.load_event();
    x.push_i32(1);
    x.eq();
    let skip = x.jump_if_zero_placeholder();
    x.push_i32(0);
    x.store_reg(0);
    x.push_i32(0);
    x.sys_act_at(sys::XFER_SET_MODE);
    to_render.push(x.jump_placeholder());
    x.patch_jump(skip);

    // Event 2: Send mode.
    x.load_event();
    x.push_i32(2);
    x.eq();
    let skip = x.jump_if_zero_placeholder();
    x.push_i32(1);
    x.store_reg(0);
    x.push_i32(1);
    x.sys_act_at(sys::XFER_SET_MODE);
    to_render.push(x.jump_placeholder());
    x.patch_jump(skip);

    // Event 3: Scan for receivers.
    x.load_event();
    x.push_i32(3);
    x.eq();
    let skip = x.jump_if_zero_placeholder();
    x.sys_act(sys::XFER_SCAN);
    to_render.push(x.jump_placeholder());
    x.patch_jump(skip);

    // Event 4: Turn Bluetooth on.
    x.load_event();
    x.push_i32(4);
    x.eq();
    let skip = x.jump_if_zero_placeholder();
    x.sys_act(sys::XFER_ENABLE_BT);
    to_render.push(x.jump_placeholder());
    x.patch_jump(skip);

    // Event 5: Save the incoming card (and send ours back).
    x.load_event();
    x.push_i32(5);
    x.eq();
    let skip = x.jump_if_zero_placeholder();
    x.push_i32(1);
    x.sys_act_at(sys::XFER_DECIDE);
    to_render.push(x.jump_placeholder());
    x.patch_jump(skip);

    // Event 6: Decline the incoming card.
    x.load_event();
    x.push_i32(6);
    x.eq();
    let skip = x.jump_if_zero_placeholder();
    x.push_i32(0);
    x.sys_act_at(sys::XFER_DECIDE);
    to_render.push(x.jump_placeholder());
    x.patch_jump(skip);

    // Events 100+i: Exchange with peer i.
    x.load_event();
    x.push_i32(100);
    x.lt();
    let to_peer_send = x.jump_if_zero_placeholder();
    to_render.push(x.jump_placeholder());
    x.patch_jump(to_peer_send);
    x.load_event();
    x.push_i32(100);
    x.sub();
    x.sys_act_at(sys::XFER_SEND_TO);
    to_render.push(x.jump_placeholder());

    // ---- Render ----------------------------------------------------------
    for patch in to_render {
        x.patch_jump(patch);
    }

    x.emit_section("CONTACT EXCHANGE");

    // Mode switch: the active mode's button is accented.
    x.load_reg(0);
    let recv_accent = x.jump_if_zero_placeholder();
    x.emit_button(1, "⬇ Receive", "Advertise your card to nearby devices", false);
    let after_recv = x.jump_placeholder();
    x.patch_jump(recv_accent);
    x.emit_button(1, "⬇ Receive", "Advertise your card to nearby devices", true);
    x.patch_jump(after_recv);

    x.load_reg(0);
    x.push_i32(1);
    x.eq();
    let send_plain = x.jump_if_zero_placeholder();
    x.emit_button(2, "⬆ Send", "Send your card to a nearby receiver", true);
    let after_send = x.jump_placeholder();
    x.patch_jump(send_plain);
    x.emit_button(2, "⬆ Send", "Send your card to a nearby receiver", false);
    x.patch_jump(after_send);

    // Live engine status.
    x.push_str("Status");
    x.sys_str(sys::XFER_STATUS);
    x.emit_card();

    // Incoming card awaiting Save/Decline.
    x.sys_i32(sys::XFER_HAS_INCOMING);
    let no_incoming = x.jump_if_zero_placeholder();
    x.emit_section("INCOMING CONTACT");
    x.sys_str(sys::XFER_INCOMING_NAME);
    x.sys_str(sys::XFER_INCOMING_DETAIL);
    x.emit_card();
    x.emit_button(5, "Save contact", "Adds them and sends your card back", true);
    x.emit_button(6, "Decline", "Ignore this card", false);
    x.patch_jump(no_incoming);

    // Bluetooth off: explain and offer the toggle instead of the mode panels.
    x.sys_i32(sys::XFER_BT_ON);
    let bt_off = x.jump_if_zero_placeholder();
    let to_panels = x.jump_placeholder();
    x.patch_jump(bt_off);
    x.push_str("Bluetooth is off");
    x.push_str("Turn Bluetooth on to exchange contacts with another MetisMesh device.");
    x.emit_card();
    x.emit_button(4, "Turn on Bluetooth", "", true);
    let to_end = x.jump_placeholder();

    // Mode panels.
    x.patch_jump(to_panels);
    x.load_reg(0);
    let to_recv = x.jump_if_zero_placeholder();

    // Send panel: Scan + one Exchange button per nearby receiver.
    x.emit_button(3, "Scan", "Find nearby receivers", true);
    x.sys_i32(sys::XFER_PEER_COUNT);
    let no_peers = x.jump_if_zero_placeholder();
    x.push_i32(0);
    x.store_reg(1);
    let loop_top = x.pc();
    x.load_reg(1);
    x.sys_i32(sys::XFER_PEER_COUNT);
    x.lt();
    let peers_done = x.jump_if_zero_placeholder();
    x.load_reg(1);
    x.sys_str_at(sys::XFER_PEER_NAME);
    x.load_reg(1);
    x.sys_str_at(sys::XFER_PEER_DETAIL);
    x.push_i32(100);
    x.load_reg(1);
    x.add();
    x.emit_button_dyn(true);
    x.load_reg(1);
    x.push_i32(1);
    x.add();
    x.store_reg(1);
    x.jump_to(loop_top);
    x.patch_jump(peers_done);
    let send_done = x.jump_placeholder();
    x.patch_jump(no_peers);
    x.push_str("No receivers yet");
    x.push_str("Open Contact Exchange → Receive on the other device, then tap Scan.");
    x.emit_card();
    x.patch_jump(send_done);
    let send_end = x.jump_placeholder();

    // Receive panel: visibility countdown + how it works.
    x.patch_jump(to_recv);
    x.sys_i32(sys::XFER_COUNTDOWN);
    let no_countdown = x.jump_if_zero_placeholder();
    x.push_str("Visible for");
    x.sys_i32(sys::XFER_COUNTDOWN);
    x.fmt_int("", "s");
    x.push_i32(1);
    x.emit_badge();
    x.patch_jump(no_countdown);
    x.push_str("How receiving works");
    x.push_str("Keep this screen open — this device stays visible for 60 seconds. A card only saves after you tap Save; then your card is sent back so you can DM each other.");
    x.emit_card();

    x.patch_jump(send_end);
    x.patch_jump(to_end);
    x.halt();
    x.finish()
}

fn verify_app(args: &Args) -> Result<(), String> {
    use metis_mesh_core::mapp;

    let path = PathBuf::from(args.require("in")?);
    let raw = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let bundle = mapp::decode(&raw).map_err(|e| format!("decode failed: {e:?}"))?;
    println!(
        "OK: {} v{} ({}) — {} bytes payload, perms=0x{:08x}, signed={}",
        bundle.manifest.name,
        bundle.manifest.version,
        bundle.manifest.id,
        bundle.payload.len(),
        bundle.manifest.permissions,
        bundle.manifest.signed
    );
    if let Some((_, pub_arg)) = args.values.iter().find(|(k, _)| k == "public") {
        let pk = parse_public(pub_arg)?;
        mapp::verify_signature(&raw, &pk)
            .map_err(|e| format!("signature verification failed: {e:?}"))?;
        println!("Ed25519 signature VALID.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use metis_mesh_core::mapp::{perm, MappManifest, RuntimeKind, CURRENT_OS_API};
    use metis_mesh_core::mapp_vm::{run_tick, HostContext, HostWidget, VmError, VmState};

    /// The Market greys out apps from the catalog's `min_os_api` before download,
    /// so it must match each signed bundle (rerun `scripts/sign-market-catalog.sh`).
    #[test]
    fn market_catalog_min_os_api_matches_bundles() {
        let market = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../market");
        let text = std::fs::read_to_string(market.join("catalog.json")).expect("catalog.json");
        let cat = metis_mesh_core::mapp::parse_catalog_json(&text).expect("catalog parses");
        assert!(!cat.apps.is_empty());
        for e in &cat.apps {
            let raw = std::fs::read(market.join(&e.file)).unwrap_or_else(|err| panic!("{}: {err}", e.file));
            let bundle = metis_mesh_core::mapp::decode(&raw).unwrap_or_else(|err| panic!("{}: {err:?}", e.file));
            assert_eq!(e.min_os_api, bundle.manifest.min_os_api, "{} min_os_api", e.id);
            assert_eq!(
                Some(e.min_firmware.as_str()),
                metis_mesh_core::mapp::firmware_for_os_api(e.min_os_api),
                "{} min_firmware",
                e.id
            );
            assert!(e.min_os_api <= CURRENT_OS_API, "{} needs an API this tree doesn't have", e.id);
        }
    }

    #[derive(Default)]
    struct XferHost {
        sent_to: Option<i32>,
        mode_send: Option<bool>,
        decided: Option<bool>,
        scanned: bool,
        incoming: bool,
    }

    impl HostContext for XferHost {
        fn node_name(&self) -> &str { "Metis-01" }
        fn public_key_short(&self) -> &str { "8F9188D1" }
        fn battery_pct(&self) -> i32 { 87 }
        fn battery_mv(&self) -> i32 { 4080 }
        fn uptime_secs(&self) -> i32 { 320 }
        fn lora_freq_mhz(&self) -> &str { "927.875 MHz" }
        fn lora_rssi(&self) -> i32 { -62 }
        fn lora_snr_x10(&self) -> i32 { 85 }
        fn contacts_count(&self) -> i32 { 14 }
        fn messages_count(&self) -> i32 { 42 }
        fn gps_has_fix(&self) -> bool { false }
        fn gps_sats(&self) -> i32 { 0 }
        fn gps_lat_e6(&self) -> i32 { 0 }
        fn gps_lon_e6(&self) -> i32 { 0 }
        fn xfer_status(&self) -> &str { "Advertising — waiting for a contact card" }
        fn xfer_peer_count(&self) -> i32 { 2 }
        fn xfer_peer_name(&self, idx: i32) -> &str {
            match idx { 0 => "Alpha", 1 => "Bravo", _ => "" }
        }
        fn xfer_peer_detail(&self, idx: i32) -> &str {
            match idx { 0 => "-55 dBm", 1 => "-70 dBm", _ => "" }
        }
        fn xfer_countdown(&self) -> i32 { 42 }
        fn xfer_has_incoming(&self) -> bool { self.incoming }
        fn xfer_incoming_name(&self) -> &str { "Summit-TDeck-7" }
        fn xfer_incoming_detail(&self) -> &str { "Companion · key 8F9188D1…" }
        fn on_xfer_scan(&mut self) { self.scanned = true; }
        fn on_xfer_send_to(&mut self, idx: i32) { self.sent_to = Some(idx); }
        fn on_xfer_decide(&mut self, accept: bool) { self.decided = Some(accept); }
        fn on_xfer_set_mode(&mut self, send: bool) { self.mode_send = Some(send); }
    }

    fn button(widgets: &[HostWidget], action_id: i32) -> Option<&HostWidget> {
        widgets.iter().find(|w| matches!(w, HostWidget::ActionButton { action_id: id, .. } if *id == action_id))
    }

    fn button_label(widgets: &[HostWidget], action_id: i32) -> Option<&str> {
        match button(widgets, action_id) {
            Some(HostWidget::ActionButton { label, .. }) => Some(label.as_str()),
            _ => None,
        }
    }

    #[test]
    fn contact_exchange_program_renders_modes_peers_and_incoming() {
        let payload = contact_exchange_payload();
        let mut host = XferHost::default();
        let mut state = VmState::new(perm::BLE);

        // Receive mode (default): accented Receive, countdown badge, no peer buttons.
        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(matches!(button(&w, 1), Some(HostWidget::ActionButton { accent: true, .. })));
        assert!(matches!(button(&w, 2), Some(HostWidget::ActionButton { accent: false, .. })));
        assert!(w.iter().any(|x| matches!(x, HostWidget::StatusBadge { value, .. } if value == "42s")));
        assert!(button(&w, 100).is_none());

        // Switch to Send: host is told, peer Exchange buttons appear.
        let w = run_tick(&payload, &mut state, 2, &mut host).unwrap();
        assert_eq!(host.mode_send, Some(true));
        assert_eq!(button_label(&w, 3), Some("Scan"));
        assert_eq!(button_label(&w, 100), Some("Alpha"));
        assert_eq!(button_label(&w, 101), Some("Bravo"));

        // Tapping a peer forwards its index; tapping Scan fires the scan action.
        run_tick(&payload, &mut state, 101, &mut host).unwrap();
        assert_eq!(host.sent_to, Some(1));
        run_tick(&payload, &mut state, 3, &mut host).unwrap();
        assert!(host.scanned);

        // Incoming card: Save/Decline show up, Save forwards accept.
        host.incoming = true;
        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(button(&w, 5).is_some() && button(&w, 6).is_some());
        run_tick(&payload, &mut state, 5, &mut host).unwrap();
        assert_eq!(host.decided, Some(true));

        // The bundle encodes/decodes with the BLE permission.
        let manifest = MappManifest {
            id: "contact_exchange".into(),
            name: "Contact Exchange".into(),
            version: "1.0.0".into(),
            author: "Metis".into(),
            description: "Swap contact cards over Bluetooth LE.".into(),
            icon: "transfer".into(),
            runtime: RuntimeKind::MetisBytecodeV1,
            permissions: perm::BLE,
            min_os_api: CURRENT_OS_API,
            signed: false,
        };
        let raw = metis_mesh_core::mapp::encode(&manifest, &payload, None).unwrap();
        let decoded = metis_mesh_core::mapp::decode(&raw).unwrap();
        assert_eq!(decoded.manifest.permissions, perm::BLE);
        assert_eq!(decoded.payload, payload);
    }

    #[derive(Default)]
    struct SigHost {
        probed: bool,
        auto: bool,
        poll: i32,
        set_auto: Option<bool>,
        set_poll: Option<i32>,
    }

    impl HostContext for SigHost {
        fn node_name(&self) -> &str { "Metis-01" }
        fn public_key_short(&self) -> &str { "8F9188D1" }
        fn battery_pct(&self) -> i32 { 87 }
        fn battery_mv(&self) -> i32 { 4080 }
        fn uptime_secs(&self) -> i32 { 320 }
        fn lora_freq_mhz(&self) -> &str { "927.875 MHz" }
        fn lora_rssi(&self) -> i32 { -62 }
        fn lora_snr_x10(&self) -> i32 { 85 }
        fn contacts_count(&self) -> i32 { 14 }
        fn messages_count(&self) -> i32 { 42 }
        fn gps_has_fix(&self) -> bool { false }
        fn gps_sats(&self) -> i32 { 0 }
        fn gps_lat_e6(&self) -> i32 { 0 }
        fn gps_lon_e6(&self) -> i32 { 0 }
        fn sig_bars(&self) -> i32 { 4 }
        fn sig_snr_str(&self) -> &str { "+7.5 dB" }
        fn sig_heard(&self) -> i32 { 23 }
        fn sig_sent_flood(&self) -> i32 { 11 }
        fn sig_sent_direct(&self) -> i32 { 3 }
        fn sig_recv_flood(&self) -> i32 { 17 }
        fn sig_recv_direct(&self) -> i32 { 5 }
        fn sig_auto_discover(&self) -> bool { self.auto }
        fn sig_poll_mins(&self) -> i32 { self.poll }
        fn on_sig_probe(&mut self) { self.probed = true; }
        fn on_sig_set_auto(&mut self, on: bool) { self.set_auto = Some(on); self.auto = on; }
        fn on_sig_set_poll(&mut self, mins: i32) { self.set_poll = Some(mins); self.poll = mins; }
    }

    #[test]
    fn signal_program_renders_metrics_and_forwards_controls() {
        let payload = signal_payload();
        let mut host = SigHost { poll: 5, ..Default::default() };
        let mut state = VmState::new(perm::RADIO_RX | perm::RADIO_TX);

        // Live metrics land in KPI rows; toggle off; 5-min interval accented.
        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::KpiRow { val1, val2, .. } if val1 == "+7.5 dB" && val2 == "4 / 5")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::KpiRow { val1, val2, .. } if val1 == "11" && val2 == "3")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::ToggleRow { action_id: 2, checked: false, .. })));
        assert!(matches!(button(&w, 11), Some(HostWidget::ActionButton { accent: true, .. })));
        assert!(matches!(button(&w, 12), Some(HostWidget::ActionButton { accent: false, .. })));

        // Controls reach the host with their arguments.
        run_tick(&payload, &mut state, 1, &mut host).unwrap();
        assert!(host.probed);
        run_tick(&payload, &mut state, 2, &mut host).unwrap();
        assert_eq!(host.set_auto, Some(true));
        run_tick(&payload, &mut state, 13, &mut host).unwrap();
        assert_eq!(host.set_poll, Some(30));

        // The bundle encodes/decodes with both radio permissions.
        let manifest = MappManifest {
            id: "signal".into(),
            name: "Signal & Traffic".into(),
            version: "1.0.0".into(),
            author: "Metis".into(),
            description: "Live SNR/RSSI and traffic counters.".into(),
            icon: "signal".into(),
            runtime: RuntimeKind::MetisBytecodeV1,
            permissions: perm::RADIO_RX | perm::RADIO_TX,
            min_os_api: CURRENT_OS_API,
            signed: false,
        };
        let raw = metis_mesh_core::mapp::encode(&manifest, &payload, None).unwrap();
        let decoded = metis_mesh_core::mapp::decode(&raw).unwrap();
        assert_eq!(decoded.manifest.permissions, perm::RADIO_RX | perm::RADIO_TX);
        assert_eq!(decoded.payload, payload);
    }

    struct AirHost;

    impl HostContext for AirHost {
        fn node_name(&self) -> &str { "Metis-01" }
        fn public_key_short(&self) -> &str { "8F9188D1" }
        fn battery_pct(&self) -> i32 { 87 }
        fn battery_mv(&self) -> i32 { 4080 }
        fn uptime_secs(&self) -> i32 { 320 }
        fn lora_freq_mhz(&self) -> &str { "927.875 MHz" }
        fn lora_rssi(&self) -> i32 { -62 }
        fn lora_snr_x10(&self) -> i32 { 85 }
        fn contacts_count(&self) -> i32 { 14 }
        fn messages_count(&self) -> i32 { 42 }
        fn gps_has_fix(&self) -> bool { false }
        fn gps_sats(&self) -> i32 { 0 }
        fn gps_lat_e6(&self) -> i32 { 0 }
        fn gps_lon_e6(&self) -> i32 { 0 }
        fn air_high_load(&self) -> bool { false }
        fn air_has_errors(&self) -> bool { true }
        fn air_avg_str(&self) -> &str { "3.2%" }
        fn air_peak_str(&self) -> &str { "12.0%" }
        fn air_tx_str(&self) -> &str { "1.5 s" }
        fn air_rx_str(&self) -> &str { "8 s" }
        fn air_budget_str(&self) -> &str { "96.8%" }
        fn air_budget_tx_str(&self) -> &str { "4 pkt" }
        fn air_budget_rx_str(&self) -> &str { "19 pkt" }
        fn air_budget_err_str(&self) -> &str { "2" }
        fn air_status_str(&self) -> &str { "Healthy" }
        fn air_split_str(&self) -> &str { "RX 84% · TX 16%" }
        fn air_graph_path(&self) -> &str { "M 0 44 L 132 22 L 264 30" }
    }

    #[test]
    fn airtime_program_renders_badge_kpis_graph_and_budget() {
        let payload = airtime_payload();
        let mut host = AirHost;
        let mut state = VmState::new(perm::RADIO_RX);

        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::StatusBadge { label, value, good: true }
            if label == "Load" && value == "Healthy")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::KpiRow { label1, val1, label2, val2 }
            if label1 == "Average" && val1 == "3.2%" && label2 == "Peak" && val2 == "12.0%")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::LineGraph { title, max_label, min_label, .. }
            if title == "60s" && max_label == "25%" && min_label == "0%")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::InfoCard { title, body }
            if title == "RX / TX" && body == "RX 84% · TX 16%")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::KpiRow { label1, val1, label2, val2 }
            if label1 == "Remaining" && val1 == "96.8%" && label2 == "Errors" && val2 == "2")));

        let manifest = MappManifest {
            id: "airtime".into(),
            name: "Airtime".into(),
            version: "1.0.0".into(),
            author: "Metis".into(),
            description: "Live LoRa duty-cycle dashboard.".into(),
            icon: "airtime".into(),
            runtime: RuntimeKind::MetisBytecodeV1,
            permissions: perm::RADIO_RX,
            min_os_api: CURRENT_OS_API,
            signed: false,
        };
        let raw = metis_mesh_core::mapp::encode(&manifest, &payload, None).unwrap();
        let decoded = metis_mesh_core::mapp::decode(&raw).unwrap();
        assert_eq!(decoded.manifest.permissions, perm::RADIO_RX);
        assert_eq!(decoded.payload, payload);
    }

    struct RfdHost {
        snap: metis_mesh_core::rf_diag::RfdSnapshot,
        scanning: bool,
        selftests: u32,
        aborts: u32,
        applied: Vec<i32>,
        pings: u32,
        filter: Option<bool>,
    }

    impl RfdHost {
        fn new(snap: metis_mesh_core::rf_diag::RfdSnapshot) -> Self {
            Self { snap, scanning: false, selftests: 0, aborts: 0, applied: Vec::new(), pings: 0, filter: None }
        }
    }

    impl HostContext for RfdHost {
        fn node_name(&self) -> &str { "Metis-01" }
        fn public_key_short(&self) -> &str { "8F9188D1" }
        fn battery_pct(&self) -> i32 { 87 }
        fn battery_mv(&self) -> i32 { 4080 }
        fn uptime_secs(&self) -> i32 { 320 }
        fn lora_freq_mhz(&self) -> &str { "927.875 MHz" }
        fn lora_rssi(&self) -> i32 { -62 }
        fn lora_snr_x10(&self) -> i32 { 85 }
        fn contacts_count(&self) -> i32 { 14 }
        fn messages_count(&self) -> i32 { 42 }
        fn gps_has_fix(&self) -> bool { false }
        fn gps_sats(&self) -> i32 { 0 }
        fn gps_lat_e6(&self) -> i32 { 0 }
        fn gps_lon_e6(&self) -> i32 { 0 }
        fn rfd_i32_at(&self, packed: i32) -> i32 { self.snap.i32_at(packed) }
        fn rfd_graph_path(&self) -> &str { &self.snap.graph_path }
        fn on_rfd_selftest(&mut self) { self.selftests += 1; }
        fn on_rfd_abort(&mut self) { self.aborts += 1; }
        fn on_rfd_apply(&mut self, fix: i32) { self.applied.push(fix); }
        fn disc_count(&self) -> i32 { metis_mesh_core::rf_diag::DEMO_REPEATERS.len() as i32 }
        fn disc_scanning(&self) -> bool { self.scanning }
        fn disc_secs_left(&self) -> i32 { 4 }
        fn disc_i32_at(&self, packed: i32) -> i32 {
            let Some(&(_, local, remote, rssi)) =
                metis_mesh_core::rf_diag::DEMO_REPEATERS.get((packed & 0xFFFF) as usize)
            else {
                return 0;
            };
            match packed >> 16 { 0 => rssi, 1 => local, 2 => 1, 5 => remote, _ => 0 }
        }
        fn disc_str_at(&self, packed: i32) -> &str {
            match (packed >> 16, metis_mesh_core::rf_diag::DEMO_REPEATERS.get((packed & 0xFFFF) as usize)) {
                (0, Some(r)) => r.0,
                _ => "",
            }
        }
        fn on_disc_scan_now(&mut self) { self.pings += 1; }
        fn on_disc_set_filter(&mut self, repeaters_only: bool) { self.filter = Some(repeaters_only); }
    }

    fn rfd_perms() -> u32 {
        perm::RADIO_RX | perm::RADIO_TX | perm::RADIO_CFG
    }

    #[test]
    fn rf_doctor_tabs_render_within_budget() {
        use metis_mesh_core::mapp_vm::MAX_WIDGETS;
        let payload = rf_doctor_payload();
        let mut host = RfdHost::new(metis_mesh_core::rf_diag::demo_snapshot(0));
        let mut state = VmState::new(rfd_perms());

        // Live (default tab): tabs, floor KPIs, graph.
        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(w.len() <= MAX_WIDGETS);
        assert!(matches!(&w[0], HostWidget::ButtonRow { buttons } if buttons.len() == 4 && buttons[0].2));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::KpiRow { label1, val1, label2, val2 }
            if label1 == "Noise floor" && val1.ends_with(" dBm") && label2 == "Quiet baseline" && val2 == "-120 dBm")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::LineGraph { svg_path, max_label, .. } if svg_path.starts_with("M ") && max_label.ends_with(" dBm"))));
        assert!(!w.iter().any(|x| matches!(x, HostWidget::Banner { .. })));

        // Noise tab: four result rows, Wi-Fi flagged.
        let w = run_tick(&payload, &mut state, 2, &mut host).unwrap();
        assert!(w.len() <= MAX_WIDGETS);
        let rows = w.iter().find_map(|x| match x {
            HostWidget::List { title, rows } if title == "Results" => Some(rows.clone()),
            _ => None,
        }).expect("results list");
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().any(|r| r.primary == "Wi-Fi" && r.secondary == "Adds +7 dB" && r.meta == "Noisy" && r.accent));
        assert!(rows.iter().any(|r| r.primary == "Screen light" && r.secondary == "Adds 0 dB" && r.meta == "OK"));

        // Reach tab: reply count, gap, repeater rows.
        let w = run_tick(&payload, &mut state, 3, &mut host).unwrap();
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::KpiRow { label1, val1, label2, val2 }
            if label1 == "Replies" && val1 == "2" && label2 == "They hear you" && val2 == "8 dB worse")));
        let rows = w.iter().find_map(|x| match x {
            HostWidget::List { rows, .. } => Some(rows.clone()),
            _ => None,
        }).expect("repeater list");
        assert_eq!(rows[0].primary, "Hilltop RPT");
        assert_eq!(rows[0].secondary, "Hears you -4 dB · you hear it 4 dB");
        assert_eq!(rows[0].meta, "-98 dBm");

        // Verdict tab: badge, finding cards, one Apply button per fix.
        let w = run_tick(&payload, &mut state, 4, &mut host).unwrap();
        assert!(w.len() <= MAX_WIDGETS);
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::StatusBadge { label, value, good: false } if label == "Health" && value == "Needs attention")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::InfoCard { title, .. } if title == "They hear you 8 dB worse")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::InfoCard { title, .. } if title == "Wi-Fi adds +7 dB")));
        let applies: Vec<i32> = w.iter().filter_map(|x| match x {
            HostWidget::ActionButton { action_id, accent: true, .. } if *action_id > 20 => Some(*action_id),
            _ => None,
        }).collect();
        assert_eq!(applies, [21, 27, 22]);
    }

    #[test]
    fn rf_doctor_forwards_actions_and_gates_radio_cfg() {
        let payload = rf_doctor_payload();
        let mut host = RfdHost::new(metis_mesh_core::rf_diag::demo_snapshot(0));
        let mut state = VmState::new(rfd_perms());
        run_tick(&payload, &mut state, 10, &mut host).unwrap();
        assert_eq!((host.selftests, state.regs[0]), (1, 1));
        run_tick(&payload, &mut state, 11, &mut host).unwrap();
        assert_eq!(host.aborts, 1);
        run_tick(&payload, &mut state, 12, &mut host).unwrap();
        assert_eq!((host.pings, host.filter, state.regs[0]), (1, Some(true), 2));
        run_tick(&payload, &mut state, 22, &mut host).unwrap();
        run_tick(&payload, &mut state, 28, &mut host).unwrap();
        run_tick(&payload, &mut state, 20, &mut host).unwrap();
        assert_eq!(host.applied, [2]);

        // While scanning the Reach tab shows progress instead of the button.
        host.scanning = true;
        let w = run_tick(&payload, &mut state, 3, &mut host).unwrap();
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::InfoCard { title, body } if title == "Pinging repeaters…" && body.ends_with("4 s"))));

        // Without RADIO_CFG the self-test and fixes are refused.
        let mut limited = VmState::new(perm::RADIO_RX | perm::RADIO_TX);
        assert_eq!(run_tick(&payload, &mut limited, 10, &mut host), Err(VmError::PermissionDenied));
        assert_eq!(run_tick(&payload, &mut limited, 22, &mut host), Err(VmError::PermissionDenied));

        // A dead radio shows the banner on every tab.
        let mut dead = metis_mesh_core::rf_diag::RfdSnapshot::idle(7, 62_500);
        dead.set(metis_mesh_core::rf_diag::key::RADIO_OK, 0);
        dead.set_findings(metis_mesh_core::rf_diag::evaluate(&Default::default()));
        let mut host = RfdHost::new(dead);
        let mut state = VmState::new(rfd_perms());
        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(w.iter().any(|x| matches!(x, HostWidget::Banner { action_id: 4, .. })));
        let w = run_tick(&payload, &mut state, 4, &mut host).unwrap();
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::InfoCard { title, .. } if title == "Radio not responding")));
    }

    #[test]
    fn rf_doctor_manifest_requires_api_v7_and_radio_cfg() {
        let manifest = MappManifest {
            id: "rf_doctor".into(),
            name: "RF Doctor".into(),
            version: "1.0.0".into(),
            author: "Metis".into(),
            description: "RF diagnostics.".into(),
            icon: "rf_doctor".into(),
            runtime: RuntimeKind::MetisBytecodeV1,
            permissions: rfd_perms(),
            min_os_api: CURRENT_OS_API,
            signed: false,
        };
        assert!(CURRENT_OS_API >= 7);
        let payload = rf_doctor_payload();
        let raw = metis_mesh_core::mapp::encode(&manifest, &payload, None).unwrap();
        let decoded = metis_mesh_core::mapp::decode(&raw).unwrap();
        assert_eq!(decoded.manifest.permissions & perm::RADIO_CFG, perm::RADIO_CFG);
        assert_eq!(decoded.payload, payload);
    }

    struct TermHost;
    impl HostContext for TermHost {
        fn node_name(&self) -> &str { "Metis-01" }
        fn public_key_short(&self) -> &str { "8F9188D1" }
        fn battery_pct(&self) -> i32 { 87 }
        fn battery_mv(&self) -> i32 { 4080 }
        fn uptime_secs(&self) -> i32 { 320 }
        fn lora_freq_mhz(&self) -> &str { "910.525 MHz" }
        fn lora_rssi(&self) -> i32 { -62 }
        fn lora_snr_x10(&self) -> i32 { 85 }
        fn contacts_count(&self) -> i32 { 14 }
        fn messages_count(&self) -> i32 { 42 }
        fn gps_has_fix(&self) -> bool { false }
        fn gps_sats(&self) -> i32 { 0 }
        fn gps_lat_e6(&self) -> i32 { 0 }
        fn gps_lon_e6(&self) -> i32 { 0 }
    }

    #[test]
    fn terminal_program_is_thin_host_shell_stub() {
        let payload = terminal_payload();
        let mut host = TermHost;
        let mut state = VmState::new(perm::RADIO_TX);
        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(w.iter().any(|x| matches!(x, HostWidget::SectionHeader { text } if text == "TERMINAL")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::InfoCard { title, body }
            if title == "Host Shell" && body.contains("OS host"))));

        let manifest = MappManifest {
            id: "terminal".into(),
            name: "Terminal".into(),
            version: "1.0.0".into(),
            author: "Metis".into(),
            description: "Local companion CLI and remote repeater admin.".into(),
            icon: "terminal".into(),
            runtime: RuntimeKind::MetisBytecodeV1,
            permissions: perm::RADIO_TX,
            min_os_api: CURRENT_OS_API,
            signed: false,
        };
        let raw = metis_mesh_core::mapp::encode(&manifest, &payload, None).unwrap();
        let decoded = metis_mesh_core::mapp::decode(&raw).unwrap();
        assert_eq!(decoded.manifest.permissions, perm::RADIO_TX);
        assert_eq!(decoded.payload, payload);
    }

    #[test]
    fn advertise_program_is_thin_host_shell_stub() {
        let payload = advertise_payload();
        let mut host = TermHost;
        let mut state = VmState::new(perm::RADIO_TX);
        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(w.iter().any(|x| matches!(x, HostWidget::SectionHeader { text } if text == "ADVERTISE")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::InfoCard { title, body }
            if title == "Host Shell" && body.contains("OS host"))));

        let manifest = MappManifest {
            id: "advertise".into(),
            name: "Advertise".into(),
            version: "1.0.0".into(),
            author: "Metis".into(),
            description: "Flood and zero-hop node adverts.".into(),
            icon: "advertise".into(),
            runtime: RuntimeKind::MetisBytecodeV1,
            permissions: perm::RADIO_TX,
            min_os_api: CURRENT_OS_API,
            signed: false,
        };
        let raw = metis_mesh_core::mapp::encode(&manifest, &payload, None).unwrap();
        let decoded = metis_mesh_core::mapp::decode(&raw).unwrap();
        assert_eq!(decoded.manifest.permissions, perm::RADIO_TX);
        assert_eq!(decoded.payload, payload);
    }

    #[test]
    fn discover_program_is_thin_host_shell_stub() {
        let payload = discover_payload();
        let mut host = TermHost;
        let mut state = VmState::new(perm::RADIO_TX);
        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(w.iter().any(|x| matches!(x, HostWidget::SectionHeader { text } if text == "DISCOVER")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::InfoCard { title, body }
            if title == "Host Shell" && body.contains("OS host"))));

        let manifest = MappManifest {
            id: "discover".into(),
            name: "Discover".into(),
            version: "1.0.0".into(),
            author: "Metis".into(),
            description: "Scan nearby mesh nodes.".into(),
            icon: "discover".into(),
            runtime: RuntimeKind::MetisBytecodeV1,
            permissions: perm::RADIO_TX,
            min_os_api: CURRENT_OS_API,
            signed: false,
        };
        let raw = metis_mesh_core::mapp::encode(&manifest, &payload, None).unwrap();
        let decoded = metis_mesh_core::mapp::decode(&raw).unwrap();
        assert_eq!(decoded.manifest.permissions, perm::RADIO_TX);
        assert_eq!(decoded.payload, payload);
    }

    #[derive(Default)]
    struct SpecHost {
        scanning: bool,
        width: i32,
        view: i32,
        toggles: u32,
        set_width: Option<i32>,
        set_view: Option<i32>,
    }

    impl HostContext for SpecHost {
        fn node_name(&self) -> &str { "Metis-01" }
        fn public_key_short(&self) -> &str { "8F9188D1" }
        fn battery_pct(&self) -> i32 { 87 }
        fn battery_mv(&self) -> i32 { 4080 }
        fn uptime_secs(&self) -> i32 { 320 }
        fn lora_freq_mhz(&self) -> &str { "910.525 MHz" }
        fn lora_rssi(&self) -> i32 { -62 }
        fn lora_snr_x10(&self) -> i32 { 85 }
        fn contacts_count(&self) -> i32 { 14 }
        fn messages_count(&self) -> i32 { 42 }
        fn gps_has_fix(&self) -> bool { false }
        fn gps_sats(&self) -> i32 { 0 }
        fn gps_lat_e6(&self) -> i32 { 0 }
        fn gps_lon_e6(&self) -> i32 { 0 }
        fn lora_preset(&self) -> &str { "US (910.525)" }
        fn lora_spectrum_path(&self) -> &str { "M 0 40 L 132 20 L 264 42" }
        fn lora_peak_dbm(&self) -> i32 { -87 }
        fn lora_noise_floor_dbm(&self) -> i32 { -112 }
        fn lora_busy_pct(&self) -> i32 { 6 }
        fn spec_scanning(&self) -> bool { self.scanning }
        fn spec_width(&self) -> i32 { self.width }
        fn spec_view(&self) -> i32 { self.view }
        fn spec_status(&self) -> &str { "Mesh paused while scanning" }
        fn spec_peak_str(&self) -> &str { "-87 dBm @ 910.525 MHz" }
        fn spec_axis_l(&self) -> &str { "903" }
        fn spec_axis_c(&self) -> &str { "915" }
        fn spec_axis_r(&self) -> &str { "927 MHz" }
        fn on_spec_scan_toggle(&mut self) { self.toggles += 1; self.scanning = !self.scanning; }
        fn on_spec_set_width(&mut self, w: i32) { self.set_width = Some(w); self.width = w; }
        fn on_spec_set_view(&mut self, v: i32) { self.set_view = Some(v); self.view = v; }
    }

    fn row_accents(widgets: &[HostWidget], row: usize) -> Vec<bool> {
        let mut seen = 0usize;
        for w in widgets {
            if let HostWidget::ButtonRow { buttons } = w {
                if seen == row {
                    return buttons.iter().map(|b| b.2).collect();
                }
                seen += 1;
            }
        }
        Vec::new()
    }

    #[test]
    fn spectrum_program_renders_waterfall_and_forwards_controls() {
        let payload = spectrum_payload();
        let mut host = SpecHost { scanning: true, ..Default::default() };
        let mut state = VmState::new(perm::RADIO_RX);

        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        // One chip row: Full width + Chan view accented by default.
        assert_eq!(row_accents(&w, 0), vec![true, false, false, false, true, false]);
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::ButtonRow { buttons }
            if buttons.len() == 6
                && buttons[4].1 == "Chan"
                && buttons[5].1 == "Band")));
        // While scanning the banner offers Stop; the waterfall carries axis labels.
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::Banner { action_id: 1, message, button, accent: true }
            if message == "Mesh paused while scanning" && button == "Stop")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::Waterfall { left_label, center_label, right_label, .. }
            if left_label == "903" && center_label == "915" && right_label == "927 MHz")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::InfoCard { title, body, .. }
            if title == "Mesh paused while scanning" && body == "-87 dBm @ 910.525 MHz")));

        // Stop forwards the toggle and the banner flips to Start.
        let w = run_tick(&payload, &mut state, 1, &mut host).unwrap();
        assert_eq!(host.toggles, 1);
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::Banner { action_id: 1, message, button, accent: false }
            if message == "Mesh live" && button == "Start")));

        // Picking the 250k width forwards width 3 and re-accents its chip.
        let w = run_tick(&payload, &mut state, 13, &mut host).unwrap();
        assert_eq!(host.set_width, Some(3));
        assert_eq!(row_accents(&w, 0), vec![false, false, false, true, true, false]);

        // Switching to Band view forwards view 1; Chan/Band stay exclusive.
        let w = run_tick(&payload, &mut state, 21, &mut host).unwrap();
        assert_eq!(host.set_view, Some(1));
        assert_eq!(row_accents(&w, 0), vec![false, false, false, true, false, true]);

        // The bundle encodes/decodes with the RX permission.
        let manifest = MappManifest {
            id: "spectrum".into(),
            name: "Spectrum".into(),
            version: "1.4.0".into(),
            author: "Metis".into(),
            description: "Swept spectrum analyzer with waterfall.".into(),
            icon: "spectrum".into(),
            runtime: RuntimeKind::MetisBytecodeV1,
            permissions: perm::RADIO_RX,
            min_os_api: CURRENT_OS_API,
            signed: false,
        };
        let raw = metis_mesh_core::mapp::encode(&manifest, &payload, None).unwrap();
        let decoded = metis_mesh_core::mapp::decode(&raw).unwrap();
        assert_eq!(decoded.manifest.permissions, perm::RADIO_RX);
        assert_eq!(decoded.payload, payload);
    }

    fn fake_image(len: usize) -> Vec<u8> {
        let mut image: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
        image[0] = ESP_IMAGE_MAGIC;
        image
    }

    fn keypair(seed_byte: u8) -> KeyPair {
        KeyPair::from_seed(Seed::new([seed_byte; 32]))
    }

    #[test]
    fn hex_round_trips() {
        let bytes = [0x00u8, 0x7f, 0x80, 0xff, 0x12];
        assert_eq!(hex_encode(&bytes), "007f80ff12");
        assert_eq!(hex_decode("007F80ff12").unwrap(), bytes.to_vec());
        assert!(hex_decode("abc").is_err());
        assert!(hex_decode("zz").is_err());
    }

    #[test]
    fn signed_image_verifies_and_tampering_is_detected() {
        let kp = keypair(3);
        let public = *kp.pk;
        let image = fake_image(8192);

        let (digest, len) = hash_stream(&image[..], image.len() as u32).unwrap();
        let file = {
            let signature = kp.sk.sign(ota::signing_message(len, &digest), None);
            let mut raw = [0u8; 64];
            raw.copy_from_slice(signature.as_ref());
            ota::encode_sig_file(&raw)
        };
        assert!(verify_parts(&public, len, &digest, &file).is_ok());

        let mut tampered = image.clone();
        tampered[4000] ^= 1;
        let (bad_digest, bad_len) = hash_stream(&tampered[..], tampered.len() as u32).unwrap();
        assert!(verify_parts(&public, bad_len, &bad_digest, &file).is_err());

        let other = keypair(4);
        assert!(verify_parts(&*other.pk, len, &digest, &file).is_err());
    }

    #[test]
    fn sign_image_file_self_checks() {
        let dir = std::env::temp_dir().join(format!("sign-firmware-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let image_path = dir.join("update.bin");
        fs::write(&image_path, fake_image(4096)).unwrap();
        let kp = keypair(5);
        let (file, digest, len) = sign_image_file(&kp, &image_path).unwrap();
        assert!(verify_parts(&*kp.pk, len, &digest, &file).is_ok());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn images_without_esp_magic_or_with_bad_sizes_are_refused() {
        let mut not_esp = fake_image(4096);
        not_esp[0] = 0x00;
        assert!(hash_stream(&not_esp[..], 4096).is_err());
        assert!(hash_stream(&fake_image(16)[..], 16).is_err(), "too small");
        assert!(hash_stream(&[][..], 0).is_err(), "empty");
    }

    #[test]
    fn length_mismatch_while_reading_is_refused() {
        let image = fake_image(4096);
        assert!(hash_stream(&image[..], 4000).is_err());
    }

    #[test]
    fn args_parse_values_and_switches() {
        let rest: Vec<String> = ["--secret", "k", "--force", "--image", "i.bin"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let args = Args::parse(&rest).unwrap();
        assert_eq!(args.require("secret").unwrap(), "k");
        assert_eq!(args.require("image").unwrap(), "i.bin");
        assert!(args.force);
        assert!(args.require("out").is_err());
        assert!(Args::parse(&["--secret".to_string()]).is_err());
        assert!(Args::parse(&["stray".to_string()]).is_err());
    }
}
