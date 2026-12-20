//! Minimal on-demand HTTPS GET client for Metis Market over `embassy-net` + `embedded-tls`.
//!
//! All large TCP and TLS 1.3 record buffers are heap-allocated (PSRAM) only for the
//! duration of an active request and freed immediately afterward, so idle RAM usage is 0 B.
//!
//! CertificateVerify is not checked (flash budget), so TLS here encrypts but cannot prove
//! who is on the other end. Trust comes from signatures the device checks itself:
//! `catalog.json` is Ed25519-signed (`catalog.json.sig`), every app/pack entry carries a
//! content `sha256` checked before install, `.mapp` bundles keep their own Ed25519 trailer,
//! and firmware images need a valid `UPDATE.SIG`. Hosts that only serve that signed
//! content ([`host_serves_signed_content`]) are therefore not certificate-pinned. Other
//! hosts (map tiles, upload endpoints) keep a **leaf certificate digest pin**
//! ([`PINNED_CERT_SHA256`]).
//!
//! Allowed hosts: `metismeshos.com` (primary Market + firmware origin), the GitHub
//! fallbacks (`raw.githubusercontent.com`, `github.com`, Releases CDN), `tile.openstreetmap.org`,
//! plus upload self-test hosts.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::marker::PhantomData;
use metis_mesh_core::ota::MAX_IMAGE_BYTES;

use embassy_net::dns::DnsQueryType;
use embassy_net::tcp::TcpSocket;
use embassy_net::Stack;
use core::cell::RefCell;
use embassy_net::IpAddress;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_io_async::Write;
use embedded_tls::{
    Aes128GcmSha256, CertificateEntryRef, CertificateRef, CertificateVerifyRef, CryptoProvider,
    TlsCipherSuite, TlsConfig, TlsConnection, TlsContext, TlsError, TlsVerifier,
};
use esp_hal::rng::Rng;
use esp_println::println;
use sha2::{Digest, Sha256};

/// Maximum downloaded body size. Matches the internal-flash emoji blob budget
/// (`288 × 4 KiB = 1,152 KiB`) so the full WADAMESH `emoji.pack` (~1.0 MiB) can
/// OTA via Market; apps/themes/wallpapers stay far under this ceiling.
pub const MAX_MARKET_DOWNLOAD_BYTES: usize = 288 * 4096;

/// Firmware image stream cap (one 5 MiB OTA slot). Used only by streaming GETs.
pub const MAX_FIRMWARE_DOWNLOAD_BYTES: usize = MAX_IMAGE_BYTES as usize;

/// Max redirects when following GitHub Releases `Location` headers.
const MAX_HTTPS_REDIRECTS: usize = 5;

/// Maximum HTTP response header slack before rejecting a response.
const MAX_HEADER_BYTES: usize = 8 * 1024;

/// Hardware TRNG adapter for `embedded-tls` (`rand_core 0.6`).
struct HwTlsRng(Rng);

impl HwTlsRng {
    fn new() -> Self {
        Self(Rng::new())
    }
}

impl rand_core::RngCore for HwTlsRng {
    fn next_u32(&mut self) -> u32 {
        self.0.random()
    }

    fn next_u64(&mut self) -> u64 {
        let hi = self.0.random() as u64;
        let lo = self.0.random() as u64;
        (hi << 32) | lo
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.0.read(dest);
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand_core::Error> {
        self.0.read(dest);
        Ok(())
    }
}

impl rand_core::CryptoRng for HwTlsRng {}

/// SHA-256 digests of trusted **leaf** certificates (verifier matches the first
/// cert in the TLS Certificate message only).
///
/// Refresh with `openssl s_client -showcerts -servername HOST -connect HOST:443`
/// then `openssl x509 -outform DER | sha256sum`. Leaves rotate ~90d.
///
/// Current pins (refresh with `openssl s_client … | openssl x509 -outform DER | sha256sum`):
/// - `raw.githubusercontent.com` leaf (2026-12-07) — expires ~2027-02
/// - `tile.openstreetmap.org` leaf (2026-12-07)
/// - `httpbin.org` leaf (2026-12-10) — Wardrive POST self-test
/// - `map.meshcore.dev` leaf (2026-12-10) — reserved for future advert uploader
/// - `github.com` leaf (2026-12-13) — Releases redirect
/// - `objects.githubusercontent.com` shares the raw.githubusercontent.com leaf pin
const PINNED_CERT_SHA256: &[[u8; 32]] = &[
    // raw.githubusercontent.com / objects.githubusercontent.com leaf (Let's Encrypt)
    [
        0x8b, 0xe5, 0x75, 0x50, 0xd6, 0x3d, 0x66, 0x8c, 0x07, 0x7e, 0x57, 0xef, 0xa6, 0x7a, 0x7f,
        0x2b, 0xe6, 0x61, 0x18, 0xf3, 0xec, 0xf5, 0xe2, 0x9f, 0x92, 0x72, 0x0e, 0x69, 0xe6, 0x8a,
        0x05, 0x5a,
    ],
    // tile.openstreetmap.org leaf (GlobalSign Atlas R46)
    [
        0x00, 0xdc, 0x4e, 0x7f, 0x9d, 0x7a, 0xd4, 0x80, 0xe7, 0xf0, 0x97, 0xf0, 0xa5, 0xe7, 0xed,
        0x76, 0x06, 0xcb, 0xf2, 0x10, 0x18, 0x1f, 0x98, 0x13, 0x02, 0x4c, 0x11, 0x6c, 0xbc, 0xe1,
        0x08, 0xe5,
    ],
    // httpbin.org leaf
    [
        0x6b, 0xa3, 0xb7, 0x42, 0xce, 0x55, 0xb5, 0xdc, 0x42, 0x56, 0x50, 0x02, 0x44, 0xb9, 0x03,
        0xb5, 0x14, 0x1c, 0x80, 0xe8, 0x4c, 0xb7, 0x7a, 0xa5, 0xbf, 0x49, 0xee, 0x31, 0x77, 0x4c,
        0xad, 0x55,
    ],
    // map.meshcore.dev leaf
    [
        0x39, 0x05, 0xd3, 0x86, 0x70, 0xac, 0xe1, 0x63, 0x54, 0x3c, 0xe9, 0x28, 0xff, 0xef, 0x46,
        0x0f, 0x1a, 0xfa, 0x62, 0x08, 0x64, 0x21, 0x71, 0x8d, 0xd4, 0xd2, 0x0e, 0x63, 0x71, 0xdc,
        0x15, 0x68,
    ],
    // github.com leaf (2026-12-13)
    [
        0x7d, 0xc4, 0xd8, 0x5c, 0xf1, 0xe3, 0x10, 0x97, 0x12, 0x25, 0xbc, 0x9a, 0x92, 0x57, 0x67,
        0x90, 0x43, 0xa2, 0x43, 0xd7, 0x0a, 0x3c, 0xc2, 0xa9, 0x1c, 0xc5, 0xd3, 0x89, 0x89, 0x2c,
        0x27, 0x76,
    ],
];

/// Hosts that only ever serve signed content to us: the Market catalog (Ed25519),
/// Market files (SHA-256 bound by that catalog, `.mapp` Ed25519 trailer) and firmware
/// images (Ed25519 `UPDATE.SIG`). The device checks those signatures itself, so it does
/// not pin these hosts' TLS certificates, which their CDNs rotate every few months.
/// TLS still encrypts the connection.
fn host_serves_signed_content(host: &str) -> bool {
    host.eq_ignore_ascii_case("metismeshos.com")
        || host.eq_ignore_ascii_case("raw.githubusercontent.com")
        || host.eq_ignore_ascii_case("objects.githubusercontent.com")
        || host.eq_ignore_ascii_case("release-assets.githubusercontent.com")
        || host.eq_ignore_ascii_case("github.com")
}

fn host_allowed(host: &str) -> bool {
    host.eq_ignore_ascii_case("metismeshos.com")
        || host.eq_ignore_ascii_case("raw.githubusercontent.com")
        || host.eq_ignore_ascii_case("objects.githubusercontent.com")
        || host.eq_ignore_ascii_case("release-assets.githubusercontent.com")
        || host.eq_ignore_ascii_case("github.com")
        || host.eq_ignore_ascii_case("tile.openstreetmap.org")
        || host.eq_ignore_ascii_case("httpbin.org")
        || host.eq_ignore_ascii_case("map.meshcore.dev")
}

/// True when `https://…` URL host is on the Market/upload allowlist.
pub fn https_url_allowed(url: &str) -> bool {
    parse_https_url(url).is_ok()
}

/// Max JSON body for Wardrive / NETWORK POST (50 MeshMapper pings ≈ few KiB).
pub const MAX_HTTPS_POST_BODY: usize = 24 * 1024;
/// Cap response body we keep after POST (status validation only needs a little).
pub const MAX_HTTPS_POST_RESP: usize = 4 * 1024;

/// TLS verifier that accepts a chain iff the **leaf** (first) cert's SHA-256 matches a pin,
/// or any presented certificate when the host only serves signed content.
struct PinnedCertVerifier<CipherSuite: TlsCipherSuite> {
    pinned_ok: bool,
    pin_required: bool,
    _marker: PhantomData<CipherSuite>,
}

impl<CipherSuite: TlsCipherSuite> PinnedCertVerifier<CipherSuite> {
    fn for_host(host: &str) -> Self {
        Self {
            pinned_ok: false,
            pin_required: !host_serves_signed_content(host),
            _marker: PhantomData,
        }
    }
}

impl<CipherSuite> TlsVerifier<CipherSuite> for PinnedCertVerifier<CipherSuite>
where
    CipherSuite: TlsCipherSuite,
{
    fn set_hostname_verification(&mut self, _hostname: &str) -> Result<(), TlsError> {
        Ok(())
    }

    fn verify_certificate(
        &mut self,
        _transcript: &CipherSuite::Hash,
        cert: CertificateRef<'_>,
    ) -> Result<(), TlsError> {
        self.pinned_ok = false;
        // Leaf only — pinning an intermediate/root DER must not satisfy the
        // handshake without that CA's private key for CertificateVerify.
        let Some(entry) = cert.entries.first() else {
            return Err(TlsError::InvalidCertificate);
        };
        let der = match entry {
            CertificateEntryRef::X509(der) | CertificateEntryRef::RawPublicKey(der) => *der,
        };
        if !self.pin_required {
            self.pinned_ok = !der.is_empty();
            return if self.pinned_ok {
                Ok(())
            } else {
                Err(TlsError::InvalidCertificate)
            };
        }
        let digest = Sha256::digest(der);
        if PINNED_CERT_SHA256
            .iter()
            .any(|pin| pin.as_slice() == digest.as_slice())
        {
            self.pinned_ok = true;
            Ok(())
        } else {
            Err(TlsError::InvalidCertificate)
        }
    }

    fn verify_signature(&mut self, _verify: CertificateVerifyRef<'_>) -> Result<(), TlsError> {
        // SECURITY LIMIT (flash budget): CertificateVerify (RSA/ECDSA over the
        // handshake transcript) is not verified here. Market apps/packs are
        // protected by signed `catalog.json` + per-file sha256 (+ `.mapp`
        // Ed25519). Map tiles remain best-effort under the leaf pin only.
        if self.pinned_ok {
            Ok(())
        } else {
            Err(TlsError::InvalidSignature)
        }
    }
}

struct PinnedCertProvider {
    rng: HwTlsRng,
    verifier: PinnedCertVerifier<Aes128GcmSha256>,
}

impl PinnedCertProvider {
    fn for_host(host: &str) -> Self {
        Self {
            rng: HwTlsRng::new(),
            verifier: PinnedCertVerifier::for_host(host),
        }
    }
}

/// How long a resolved address is reused. Each Market sync makes several requests to the
/// same host; looking it up once keeps a slow or flaky router DNS out of the way.
const DNS_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const DNS_CACHE_SLOTS: usize = 6;
/// Per-attempt budget; [`resolve_host`] makes up to [`DNS_ATTEMPTS`] attempts.
const DNS_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(6);
const DNS_ATTEMPTS: u64 = 3;

type DnsCache = Vec<(String, IpAddress, Instant)>;

static DNS_CACHE: BlockingMutex<CriticalSectionRawMutex, RefCell<DnsCache>> =
    BlockingMutex::new(RefCell::new(Vec::new()));

/// Forgets every cached address (call when joining a network).
pub fn dns_cache_clear() {
    DNS_CACHE.lock(|c| c.borrow_mut().clear());
}

/// Drops `host` so the next request looks it up again (after a failed connect).
fn dns_cache_forget(host: &str) {
    DNS_CACHE.lock(|c| c.borrow_mut().retain(|(h, _, _)| !h.eq_ignore_ascii_case(host)));
}

/// Resolves `host` to an IPv4 address: cached when fresh, otherwise up to
/// [`DNS_ATTEMPTS`] lookups with a short back-off between them.
async fn resolve_host(stack: Stack<'_>, host: &str) -> Result<IpAddress, String> {
    let now = Instant::now();
    let cached = DNS_CACHE.lock(|c| {
        c.borrow()
            .iter()
            .find(|(h, _, until)| h.eq_ignore_ascii_case(host) && *until > now)
            .map(|(_, ip, _)| *ip)
    });
    if let Some(ip) = cached {
        return Ok(ip);
    }
    let mut last_err = String::from("DNS timed out");
    for attempt in 0..DNS_ATTEMPTS {
        if attempt > 0 {
            Timer::after(Duration::from_millis(500 * attempt)).await;
        }
        let t0 = Instant::now();
        match with_timeout(DNS_ATTEMPT_TIMEOUT, stack.dns_query(host, DnsQueryType::A)).await {
            Ok(Ok(addrs)) => {
                let Some(&ip) = addrs.first() else {
                    last_err = String::from("DNS returned no address");
                    continue;
                };
                println!(
                    "https: DNS {host} -> {ip} ({} ms, attempt {})",
                    t0.elapsed().as_millis(),
                    attempt + 1
                );
                DNS_CACHE.lock(|c| {
                    let mut c = c.borrow_mut();
                    c.retain(|(h, _, until)| !h.eq_ignore_ascii_case(host) && *until > now);
                    if c.len() >= DNS_CACHE_SLOTS {
                        c.remove(0);
                    }
                    c.push((String::from(host), ip, Instant::now() + DNS_CACHE_TTL));
                });
                return Ok(ip);
            }
            Ok(Err(e)) => last_err = format!("DNS failed ({e:?})"),
            Err(_) => last_err = String::from("DNS timed out"),
        }
        println!("https: DNS {host} attempt {} failed: {last_err}", attempt + 1);
    }
    Err(last_err)
}

/// Opens a TCP connection to `host:port`, dropping a cached address that no longer answers.
async fn connect_tcp(
    socket: &mut TcpSocket<'_>,
    stack: Stack<'_>,
    host: &str,
    port: u16,
) -> Result<(), String> {
    let ip = resolve_host(stack, host).await?;
    let result = match with_timeout(Duration::from_secs(12), socket.connect((ip, port))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("TCP connect failed ({e:?})")),
        Err(_) => Err(String::from("TCP connect timed out")),
    };
    if result.is_err() {
        dns_cache_forget(host);
    }
    result
}

impl CryptoProvider for PinnedCertProvider {
    type CipherSuite = Aes128GcmSha256;
    type Signature = [u8; 0];

    fn rng(&mut self) -> impl rand_core::CryptoRngCore {
        &mut self.rng
    }

    fn verifier(&mut self) -> Result<&mut impl TlsVerifier<Aes128GcmSha256>, TlsError> {
        Ok(&mut self.verifier)
    }
}

/// Parses an `https://host[:port]/path` URL into `(host, port, path)`.
fn parse_https_url(url: &str) -> Result<(&str, u16, &str), &'static str> {
    let rest = url
        .strip_prefix("https://")
        .ok_or("URL must start with https://")?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err("empty host");
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            let port = p.parse::<u16>().map_err(|_| "invalid port")?;
            (h, port)
        }
        None => (authority, 443),
    };
    if host.is_empty() {
        return Err("empty host");
    }
    if !host_allowed(host) {
        return Err("HTTPS host not in allowlist");
    }
    Ok((host, port, path))
}

/// Decodes an HTTP/1.1 `Transfer-Encoding: chunked` body.
fn decode_chunked(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let line_end = raw[pos..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("bad chunk header")?;
        let size_line = core::str::from_utf8(&raw[pos..pos + line_end])
            .map_err(|_| "bad chunk utf8")?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex, 16).map_err(|_| "bad chunk size")?;
        pos += line_end + 2;
        if chunk_len == 0 {
            return Ok(out);
        }
        if out.len().saturating_add(chunk_len) > max_bytes {
            return Err("download too large");
        }
        if pos + chunk_len > raw.len() {
            return Err("truncated chunk");
        }
        out.extend_from_slice(&raw[pos..pos + chunk_len]);
        pos += chunk_len;
        if raw.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

/// Performs an HTTPS GET request and returns the raw response body bytes.
pub async fn fetch_https(
    stack: Stack<'_>,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    fetch_https_with_ua(stack, url, max_bytes, "MetisMeshOS/0.1").await
}

/// HTTPS GET with a caller-provided User-Agent (tile servers require a
/// descriptive one per their usage policy). Follows up to [`MAX_HTTPS_REDIRECTS`]
/// allowlisted redirects (GitHub Releases).
pub async fn fetch_https_with_ua(
    stack: Stack<'_>,
    url: &str,
    max_bytes: usize,
    user_agent: &str,
) -> Result<Vec<u8>, String> {
    let mut current = String::from(url);
    for _ in 0..=MAX_HTTPS_REDIRECTS {
        match https_get_buffered(stack, &current, max_bytes, user_agent).await? {
            HttpsOutcome::Body(body) => {
                println!("Metis Mesh OS: HTTPS 200 OK ({} B)", body.len());
                return Ok(body);
            }
            HttpsOutcome::Redirect(next) => {
                println!("Metis Mesh OS: HTTPS redirect -> {next}");
                current = next;
            }
        }
    }
    Err(String::from("Too many redirects"))
}

enum HttpsOutcome {
    Body(Vec<u8>),
    Redirect(String),
}

fn location_to_url(host: &str, location: &str) -> Result<String, String> {
    let loc = location.trim();
    if loc.starts_with("https://") {
        parse_https_url(loc).map_err(String::from)?;
        return Ok(String::from(loc));
    }
    if loc.starts_with('/') {
        let mut out = String::from("https://");
        out.push_str(host);
        out.push_str(loc);
        parse_https_url(&out).map_err(String::from)?;
        return Ok(out);
    }
    Err(String::from("Unsupported redirect Location"))
}

async fn https_get_buffered(
    stack: Stack<'_>,
    url: &str,
    max_bytes: usize,
    user_agent: &str,
) -> Result<HttpsOutcome, String> {
    let (host, port, path) = parse_https_url(url).map_err(String::from)?;
    let host_owned = String::from(host);
    let path_owned = String::from(path);
    println!(
        "Metis Mesh OS: HTTPS GET https://{}:{}{}",
        host_owned, port, path_owned
    );

    let mut tcp_rx = Box::new([0u8; 8192]);
    let mut tcp_tx = Box::new([0u8; 8192]);
    let mut socket = TcpSocket::new(stack, &mut *tcp_rx, &mut *tcp_tx);
    socket.set_timeout(Some(Duration::from_secs(15)));
    connect_tcp(&mut socket, stack, &host_owned, port).await?;

    let mut tls_rx = Box::new([0u8; 16_640]);
    let mut tls_tx = Box::new([0u8; 16_640]);
    let config = TlsConfig::new()
        .with_server_name(host_owned.as_str())
        .enable_rsa_signatures();
    let mut tls = TlsConnection::new(socket, &mut *tls_rx, &mut *tls_tx);
    let mut provider = PinnedCertProvider::for_host(&host_owned);
    with_timeout(
        Duration::from_secs(15),
        tls.open(TlsContext::new(&config, &mut provider)),
    )
    .await
    .map_err(|_| String::from("TLS handshake timed out"))?
    .map_err(|e| format!("TLS failed ({e:?})"))?;

    let req = format!(
        "GET {path_owned} HTTP/1.1\r\nHost: {host_owned}\r\nUser-Agent: {user_agent}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    with_timeout(Duration::from_secs(10), tls.write_all(req.as_bytes()))
        .await
        .map_err(|_| String::from("HTTP write timed out"))?
        .map_err(|e| format!("HTTP write failed ({e:?})"))?;
    let _ = with_timeout(Duration::from_secs(5), tls.flush()).await;

    let hard_cap = max_bytes.saturating_add(MAX_HEADER_BYTES);
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = alloc::vec![0u8; 4096];
    loop {
        match with_timeout(Duration::from_secs(15), tls.read(&mut chunk)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                if raw.len().saturating_add(n) > hard_cap {
                    return Err(String::from("Response too large"));
                }
                raw.extend_from_slice(&chunk[..n]);
            }
            Ok(Err(_e)) => {
                if !raw.is_empty() {
                    break;
                }
                return Err(String::from("TLS read error"));
            }
            Err(_) => {
                if !raw.is_empty() {
                    break;
                }
                return Err(String::from("HTTP read timed out"));
            }
        }
    }

    let _ = tls.close().await;

    let hdr_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| String::from("Malformed HTTP response"))?;
    let headers_str = core::str::from_utf8(&raw[..hdr_end])
        .map_err(|_| String::from("Invalid HTTP headers"))?;
    let status_line = headers_str.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    if matches!(status_code, 301 | 302 | 303 | 307 | 308) {
        let mut location = None;
        for line in headers_str.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("location") {
                    location = Some(v.trim());
                    break;
                }
            }
        }
        let loc = location.ok_or_else(|| String::from("Redirect without Location"))?;
        return Ok(HttpsOutcome::Redirect(location_to_url(&host_owned, loc)?));
    }
    if status_code != 200 {
        return Err(format!("HTTP {status_code}"));
    }

    let mut is_chunked = false;
    let mut content_len: Option<usize> = None;
    for line in headers_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().ok();
            }
        }
    }

    let body_slice = &raw[hdr_end + 4..];
    let body = if is_chunked {
        decode_chunked(body_slice, max_bytes).map_err(String::from)?
    } else if let Some(expected) = content_len {
        if expected > max_bytes {
            return Err(String::from("File too large"));
        }
        if body_slice.len() < expected {
            return Err(String::from("Truncated download"));
        }
        body_slice[..expected].to_vec()
    } else {
        if body_slice.len() > max_bytes {
            return Err(String::from("File too large"));
        }
        body_slice.to_vec()
    };
    Ok(HttpsOutcome::Body(body))
}

/// Streams an HTTPS GET body into an embassy channel (back-pressure via `send`).
/// Follows allowlisted redirects. Chunked transfer-encoding is not supported
/// (GitHub CDN uses Content-Length for release assets).
///
/// Never blocks forever on the consumer: a chunk that waits longer than `handoff_timeout`
/// for the channel, or `keep_going()` turning false, ends the stream with an error.
pub async fn stream_https_to_channel<const N: usize>(
    stack: Stack<'_>,
    url: &str,
    max_bytes: usize,
    user_agent: &str,
    chunks: &embassy_sync::channel::Channel<
        embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
        Vec<u8>,
        N,
    >,
    handoff_timeout: Duration,
    keep_going: &dyn Fn() -> bool,
) -> Result<u32, String> {
    let mut current = String::from(url);
    let sink = ChunkSink {
        chunks,
        handoff_timeout,
        keep_going,
    };
    for _ in 0..=MAX_HTTPS_REDIRECTS {
        if !keep_going() {
            return Err(String::from("Cancelled"));
        }
        match https_get_stream(stack, &current, max_bytes, user_agent, &sink).await? {
            HttpsStreamOutcome::Done(n) => {
                println!("Metis Mesh OS: HTTPS stream 200 OK ({n} B)");
                return Ok(n);
            }
            HttpsStreamOutcome::Redirect(next) => {
                println!("Metis Mesh OS: HTTPS stream redirect -> {next}");
                current = next;
            }
        }
    }
    Err(String::from("Too many redirects"))
}

enum HttpsStreamOutcome {
    Done(u32),
    Redirect(String),
}

/// Consumer side of [`stream_https_to_channel`].
struct ChunkSink<'c, const N: usize> {
    chunks: &'c embassy_sync::channel::Channel<
        embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
        Vec<u8>,
        N,
    >,
    handoff_timeout: Duration,
    keep_going: &'c dyn Fn() -> bool,
}

impl<const N: usize> ChunkSink<'_, N> {
    async fn push(&self, data: &[u8]) -> Result<(), String> {
        if !(self.keep_going)() {
            return Err(String::from("Cancelled"));
        }
        with_timeout(self.handoff_timeout, self.chunks.send(data.to_vec()))
            .await
            .map_err(|_| String::from("Installer stopped taking data"))
    }
}

async fn https_get_stream<const N: usize>(
    stack: Stack<'_>,
    url: &str,
    max_bytes: usize,
    user_agent: &str,
    sink: &ChunkSink<'_, N>,
) -> Result<HttpsStreamOutcome, String> {
    let (host, port, path) = parse_https_url(url).map_err(String::from)?;
    let host_owned = String::from(host);
    let path_owned = String::from(path);
    println!(
        "Metis Mesh OS: HTTPS STREAM https://{}:{}{}",
        host_owned, port, path_owned
    );

    let mut tcp_rx = Box::new([0u8; 8192]);
    let mut tcp_tx = Box::new([0u8; 8192]);
    let mut socket = TcpSocket::new(stack, &mut *tcp_rx, &mut *tcp_tx);
    socket.set_timeout(Some(Duration::from_secs(30)));
    connect_tcp(&mut socket, stack, &host_owned, port).await?;

    let mut tls_rx = Box::new([0u8; 16_640]);
    let mut tls_tx = Box::new([0u8; 16_640]);
    let config = TlsConfig::new()
        .with_server_name(host_owned.as_str())
        .enable_rsa_signatures();
    let mut tls = TlsConnection::new(socket, &mut *tls_rx, &mut *tls_tx);
    let mut provider = PinnedCertProvider::for_host(&host_owned);
    with_timeout(
        Duration::from_secs(15),
        tls.open(TlsContext::new(&config, &mut provider)),
    )
    .await
    .map_err(|_| String::from("TLS handshake timed out"))?
    .map_err(|e| format!("TLS failed ({e:?})"))?;

    let req = format!(
        "GET {path_owned} HTTP/1.1\r\nHost: {host_owned}\r\nUser-Agent: {user_agent}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    with_timeout(Duration::from_secs(10), tls.write_all(req.as_bytes()))
        .await
        .map_err(|_| String::from("HTTP write timed out"))?
        .map_err(|e| format!("HTTP write failed ({e:?})"))?;
    let _ = with_timeout(Duration::from_secs(5), tls.flush()).await;

    let mut header_buf = Vec::with_capacity(1024);
    let mut chunk = alloc::vec![0u8; 4096];
    let mut hdr_end = None;
    loop {
        match with_timeout(Duration::from_secs(30), tls.read(&mut chunk)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                if header_buf.len().saturating_add(n) > MAX_HEADER_BYTES + 4096 {
                    return Err(String::from("HTTP headers too large"));
                }
                header_buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = header_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    hdr_end = Some(pos);
                    break;
                }
            }
            Ok(Err(_)) | Err(_) => {
                if header_buf.is_empty() {
                    return Err(String::from("TLS read error before headers"));
                }
                break;
            }
        }
    }
    let hdr_end = hdr_end.ok_or_else(|| String::from("Malformed HTTP response"))?;
    let headers_str = core::str::from_utf8(&header_buf[..hdr_end])
        .map_err(|_| String::from("Invalid HTTP headers"))?;
    let status_line = headers_str.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    if matches!(status_code, 301 | 302 | 303 | 307 | 308) {
        let mut location = None;
        for line in headers_str.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("location") {
                    location = Some(v.trim());
                    break;
                }
            }
        }
        let loc = location.ok_or_else(|| String::from("Redirect without Location"))?;
        let _ = tls.close().await;
        return Ok(HttpsStreamOutcome::Redirect(location_to_url(
            &host_owned, loc,
        )?));
    }
    if status_code != 200 {
        return Err(format!("HTTP {status_code}"));
    }

    let mut is_chunked = false;
    let mut content_len: Option<usize> = None;
    for line in headers_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().ok();
            }
        }
    }
    if is_chunked {
        return Err(String::from("Chunked stream not supported for firmware"));
    }
    if let Some(expected) = content_len {
        if expected > max_bytes {
            return Err(String::from("File too large"));
        }
    }

    let mut total = 0u32;
    let initial = &header_buf[hdr_end + 4..];
    if !initial.is_empty() {
        total = total.saturating_add(initial.len() as u32);
        if total as usize > max_bytes {
            return Err(String::from("File too large"));
        }
        sink.push(initial).await?;
    }
    loop {
        match with_timeout(Duration::from_secs(30), tls.read(&mut chunk)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                total = total.saturating_add(n as u32);
                if total as usize > max_bytes {
                    return Err(String::from("File too large"));
                }
                sink.push(&chunk[..n]).await?;
            }
            Ok(Err(_)) | Err(_) => break,
        }
        if let Some(expected) = content_len {
            if total as usize >= expected {
                break;
            }
        }
    }
    let _ = tls.close().await;
    if let Some(expected) = content_len {
        if total as usize != expected {
            return Err(String::from("Truncated download"));
        }
    }
    Ok(HttpsStreamOutcome::Done(total))
}

/// HTTPS POST with JSON body. Optional `api_key` becomes `X-API-Key`.
/// Accepts any 2xx status. Returns response body (may be empty).
pub async fn post_https_json(
    stack: Stack<'_>,
    url: &str,
    body: &str,
    api_key: &str,
    max_resp: usize,
) -> Result<(u16, Vec<u8>), String> {
    if body.len() > MAX_HTTPS_POST_BODY {
        return Err(String::from("POST body too large"));
    }
    let (host, port, path) = parse_https_url(url).map_err(String::from)?;
    println!(
        "Metis Mesh OS: HTTPS POST https://{}:{}{} ({} B)",
        host,
        port,
        path,
        body.len()
    );

    let mut tcp_rx = Box::new([0u8; 8192]);
    let mut tcp_tx = Box::new([0u8; 8192]);
    let mut socket = TcpSocket::new(stack, &mut *tcp_rx, &mut *tcp_tx);
    socket.set_timeout(Some(Duration::from_secs(15)));
    connect_tcp(&mut socket, stack, host, port).await?;

    let mut tls_rx = Box::new([0u8; 16_640]);
    let mut tls_tx = Box::new([0u8; 16_640]);
    let config = TlsConfig::new()
        .with_server_name(host)
        .enable_rsa_signatures();
    let mut tls = TlsConnection::new(socket, &mut *tls_rx, &mut *tls_tx);
    let mut provider = PinnedCertProvider::for_host(host);
    with_timeout(
        Duration::from_secs(15),
        tls.open(TlsContext::new(&config, &mut provider)),
    )
    .await
    .map_err(|_| String::from("TLS handshake timed out"))?
    .map_err(|e| format!("TLS failed ({e:?})"))?;

    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: MetisMeshOS/0.1\r\nAccept: */*\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if !api_key.is_empty() {
        req.push_str("X-API-Key: ");
        req.push_str(api_key);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    req.push_str(body);

    with_timeout(Duration::from_secs(15), tls.write_all(req.as_bytes()))
        .await
        .map_err(|_| String::from("HTTP write timed out"))?
        .map_err(|e| format!("HTTP write failed ({e:?})"))?;
    let _ = with_timeout(Duration::from_secs(5), tls.flush()).await;

    let hard_cap = max_resp.saturating_add(MAX_HEADER_BYTES);
    let mut raw = Vec::with_capacity(2048);
    let mut chunk = alloc::vec![0u8; 2048];
    loop {
        match with_timeout(Duration::from_secs(15), tls.read(&mut chunk)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                if raw.len().saturating_add(n) > hard_cap {
                    return Err(String::from("Response too large"));
                }
                raw.extend_from_slice(&chunk[..n]);
            }
            Ok(Err(_)) => {
                if !raw.is_empty() {
                    break;
                }
                return Err(String::from("TLS read error"));
            }
            Err(_) => {
                if !raw.is_empty() {
                    break;
                }
                return Err(String::from("HTTP read timed out"));
            }
        }
    }
    let _ = tls.close().await;

    let hdr_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| String::from("Malformed HTTP response"))?;
    let headers_str = core::str::from_utf8(&raw[..hdr_end])
        .map_err(|_| String::from("Invalid HTTP headers"))?;
    let status_line = headers_str.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..300).contains(&status_code) {
        return Err(format!("HTTP {status_code}"));
    }

    let mut is_chunked = false;
    let mut content_len: Option<usize> = None;
    for line in headers_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().ok();
            }
        }
    }

    let body_slice = &raw[hdr_end + 4..];
    let resp_body = if is_chunked {
        decode_chunked(body_slice, max_resp).map_err(String::from)?
    } else if let Some(expected) = content_len {
        if expected > max_resp {
            return Err(String::from("Response too large"));
        }
        body_slice[..expected.min(body_slice.len())].to_vec()
    } else {
        body_slice[..body_slice.len().min(max_resp)].to_vec()
    };

    println!(
        "Metis Mesh OS: HTTPS POST {status_code} ({} B resp)",
        resp_body.len()
    );
    Ok((status_code, resp_body))
}

type HttpsConn<'a> = TlsConnection<'a, TcpSocket<'a>, Aes128GcmSha256>;

/// Parsed HTTP response head:
/// (status, content_length, chunked, close_after, head_len).
fn parse_head(raw: &[u8]) -> Option<(u16, Option<usize>, bool, bool, usize)> {
    let hdr_end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let headers_str = core::str::from_utf8(&raw[..hdr_end]).ok()?;
    let status = headers_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut content_length = None;
    let mut chunked = false;
    let mut close_after = false;
    for line in headers_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim().to_ascii_lowercase();
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.parse::<usize>().ok();
            } else if k.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked") {
                chunked = true;
            } else if k.eq_ignore_ascii_case("connection") && v.contains("close") {
                close_after = true;
            }
        }
    }
    Some((status, content_length, chunked, close_after, hdr_end + 4))
}

/// Streaming variant of [`decode_chunked`]: `Ok(None)` means more bytes are
/// needed; on success returns the body and the number of bytes consumed
/// (so pipelined leftovers survive for the next response).
fn try_decode_chunked(raw: &[u8], max_bytes: usize) -> Result<Option<(Vec<u8>, usize)>, &'static str> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let Some(line_end) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let size_line =
            core::str::from_utf8(&raw[pos..pos + line_end]).map_err(|_| "bad chunk utf8")?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex, 16).map_err(|_| "bad chunk size")?;
        pos += line_end + 2;
        if chunk_len == 0 {
            // Trailer lines until an empty line.
            loop {
                let Some(le) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
                    return Ok(None);
                };
                if le == 0 {
                    return Ok(Some((out, pos + 2)));
                }
                pos += le + 2;
            }
        }
        if out.len().saturating_add(chunk_len) > max_bytes {
            return Err("download too large");
        }
        if raw.len() < pos + chunk_len + 2 {
            // Chunk data and/or its trailing CRLF still in flight.
            return Ok(None);
        }
        out.extend_from_slice(&raw[pos..pos + chunk_len]);
        pos += chunk_len + 2; // data + CRLF
    }
}

struct BatchItem {
    result: Result<Vec<u8>, String>,
    /// The connection can carry the next request.
    reusable: bool,
}

/// Writes one GET on an open keep-alive connection and reads its full
/// response, consuming exactly the response bytes from `leftover`.
async fn read_batch_item(
    tls: &mut HttpsConn<'_>,
    leftover: &mut Vec<u8>,
    scratch: &mut [u8],
    host: &str,
    path: &str,
    max_bytes: usize,
    user_agent: &str,
) -> BatchItem {
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: {user_agent}\r\nAccept: */*\r\nConnection: keep-alive\r\n\r\n"
    );
    let wrote = with_timeout(Duration::from_secs(10), tls.write_all(req.as_bytes())).await;
    if !matches!(wrote, Ok(Ok(()))) {
        return BatchItem {
            result: Err(String::from("HTTP write failed")),
            reusable: false,
        };
    }
    let _ = with_timeout(Duration::from_secs(5), tls.flush()).await;

    loop {
        if let Some((status, content_length, chunked, close_after, head_len)) = parse_head(leftover) {
            if chunked {
                match try_decode_chunked(&leftover[head_len..], max_bytes) {
                    Ok(Some((body, used))) => {
                        leftover.drain(..head_len + used);
                        return BatchItem {
                            result: if status == 200 {
                                Ok(body)
                            } else {
                                Err(format!("HTTP {status}"))
                            },
                            reusable: !close_after,
                        };
                    }
                    Ok(None) => {}
                    Err(e) => {
                        return BatchItem {
                            result: Err(String::from(e)),
                            reusable: false,
                        }
                    }
                }
            } else if let Some(n) = content_length {
                if n > max_bytes {
                    return BatchItem {
                        result: Err(String::from("File too large")),
                        reusable: false,
                    };
                }
                if leftover.len() >= head_len + n {
                    let body = leftover[head_len..head_len + n].to_vec();
                    leftover.drain(..head_len + n);
                    return BatchItem {
                        result: if status == 200 {
                            Ok(body)
                        } else {
                            Err(format!("HTTP {status}"))
                        },
                        reusable: !close_after,
                    };
                }
            }
            // No framing headers: this read continues until EOF below.
        } else if leftover.len() > MAX_HEADER_BYTES {
            return BatchItem {
                result: Err(String::from("Response headers too large")),
                reusable: false,
            };
        }

        match with_timeout(Duration::from_secs(15), tls.read(scratch)).await {
            Ok(Ok(0)) | Ok(Err(_)) => {
                // Peer closed: only an unframed body can still be valid.
                if let Some((status, None, false, _, head_len)) = parse_head(leftover) {
                    let body = leftover[head_len..].to_vec();
                    if body.len() <= max_bytes {
                        leftover.clear();
                        return BatchItem {
                            result: if status == 200 {
                                Ok(body)
                            } else {
                                Err(format!("HTTP {status}"))
                            },
                            reusable: false,
                        };
                    }
                }
                return BatchItem {
                    result: Err(String::from("Connection closed early")),
                    reusable: false,
                };
            }
            Ok(Ok(n)) => {
                if leftover.len().saturating_add(n) > max_bytes.saturating_add(MAX_HEADER_BYTES) {
                    return BatchItem {
                        result: Err(String::from("Response too large")),
                        reusable: false,
                    };
                }
                leftover.extend_from_slice(&scratch[..n]);
            }
            Err(_) => {
                return BatchItem {
                    result: Err(String::from("HTTP read timed out")),
                    reusable: false,
                }
            }
        }
    }
}

/// Fetches several same-host paths over ONE keep-alive HTTPS connection
/// (one DNS + TCP + TLS handshake, reused for every path), reconnecting
/// once if the connection dies mid-batch. Phase timings are logged.
async fn fetch_group(
    stack: Stack<'_>,
    host: &str,
    port: u16,
    paths: &[&str],
    max_bytes: usize,
    user_agent: &str,
) -> Vec<Result<Vec<u8>, String>> {
    let mut results: Vec<Result<Vec<u8>, String>> = Vec::with_capacity(paths.len());
    let mut tcp_rx = Box::new([0u8; 16384]);
    let mut tcp_tx = Box::new([0u8; 16384]);
    let mut tls_rx = Box::new([0u8; 16_640]);
    let mut tls_tx = Box::new([0u8; 16_640]);
    let mut scratch = alloc::vec![0u8; 8192];
    let mut leftover: Vec<u8> = Vec::new();
    let mut rounds = 0;
    while results.len() < paths.len() && rounds < 2 {
        rounds += 1;
        leftover.clear();
        let t0 = Instant::now();
        let mut socket = TcpSocket::new(stack, &mut *tcp_rx, &mut *tcp_tx);
        socket.set_timeout(Some(Duration::from_secs(15)));
        if let Err(e) = connect_tcp(&mut socket, stack, host, port).await {
            println!("https: batch connect to {host} failed: {e}");
            break;
        }
        let connect_ms = t0.elapsed().as_millis();
        let config = TlsConfig::new()
            .with_server_name(host)
            .enable_rsa_signatures();
        let mut tls = TlsConnection::new(socket, &mut *tls_rx, &mut *tls_tx);
        let mut provider = PinnedCertProvider::for_host(host);
        let t2 = Instant::now();
        let opened = with_timeout(
            Duration::from_secs(20),
            tls.open(TlsContext::new(&config, &mut provider)),
        )
        .await;
        match opened {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                println!("https: batch TLS failed ({e:?})");
                break;
            }
            Err(_) => {
                println!("https: batch TLS timed out");
                break;
            }
        }
        println!(
            "https: {host} batch — dns+tcp {connect_ms} ms, tls {} ms (one handshake, reused for {} file(s))",
            t2.elapsed().as_millis(),
            paths.len() - results.len()
        );
        let mut dead = false;
        while results.len() < paths.len() && !dead {
            let path = paths[results.len()];
            let t3 = Instant::now();
            let item = read_batch_item(
                &mut tls,
                &mut leftover,
                &mut scratch,
                host,
                path,
                max_bytes,
                user_agent,
            )
            .await;
            match &item.result {
                Ok(body) => println!(
                    "https: {path} -> {} B in {} ms",
                    body.len(),
                    t3.elapsed().as_millis()
                ),
                Err(e) => println!("https: {path} -> error: {e}"),
            }
            dead = !item.reusable;
            results.push(item.result);
        }
        let _ = tls.close().await;
    }
    while results.len() < paths.len() {
        results.push(Err(String::from("HTTPS connection failed")));
    }
    results
}

/// Fetches a batch of HTTPS URLs, one result per URL in input order.
/// Consecutive URLs sharing a host:port ride a single keep-alive
/// connection (see [`fetch_group`]); anything else gets its own group.
/// This is what makes multi-tile map downloads fast: one TLS handshake
/// per batch instead of one per tile.
pub async fn fetch_https_batch(
    stack: Stack<'_>,
    urls: &[String],
    max_bytes: usize,
    user_agent: &str,
) -> Vec<Result<Vec<u8>, String>> {
    let mut results: Vec<Result<Vec<u8>, String>> = Vec::with_capacity(urls.len());
    let mut i = 0usize;
    while i < urls.len() {
        let Ok((host, port, _)) = parse_https_url(&urls[i]) else {
            results.push(Err(String::from("bad URL")));
            i += 1;
            continue;
        };
        let mut j = i + 1;
        while j < urls.len() {
            match parse_https_url(&urls[j]) {
                Ok((h, p, _)) if h == host && p == port => j += 1,
                _ => break,
            }
        }
        let paths: Vec<&str> = (i..j)
            .map(|k| parse_https_url(&urls[k]).map(|(_, _, p)| p).unwrap_or("/"))
            .collect();
        let mut group = fetch_group(stack, host, port, &paths, max_bytes, user_agent).await;
        results.append(&mut group);
        i = j;
    }
    results
}
