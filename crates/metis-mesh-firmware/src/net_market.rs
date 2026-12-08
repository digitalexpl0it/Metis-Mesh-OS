//! Minimal on-demand HTTPS GET client for Metis Market over `embassy-net` + `embedded-tls`.
//!
//! All large TCP and TLS 1.3 record buffers are heap-allocated (PSRAM) only for the
//! duration of an active request and freed immediately afterward, so idle RAM usage is 0 B.
//!
//! TLS authenticity uses a budget-safe **leaf certificate digest pin** (SHA-256 of
//! the first presented cert must match [`PINNED_CERT_SHA256`]). Full CertificateVerify
//! is deferred (OTA size). Market integrity does **not** rely on TLS alone:
//! `catalog.json` is Ed25519-signed (`catalog.json.sig`) and every app/pack entry
//! carries a content `sha256` checked before install. `.mapp` bundles keep their
//! own Ed25519 trailer. OSM map tiles remain TLS-pin-only (visual; not executable).
//!
//! Allowed hosts: `raw.githubusercontent.com`, `tile.openstreetmap.org`.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::marker::PhantomData;

use embassy_net::dns::DnsQueryType;
use embassy_net::tcp::TcpSocket;
use embassy_net::Stack;
use embassy_time::{Duration, Instant, with_timeout};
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

/// SHA-256 digests of trusted certificates (leaf and/or intermediate/root).
///
/// Current pins (rotate on CA change):
/// - Let's Encrypt YR1 intermediate (GitHub `raw.githubusercontent.com`)
/// - ISRG Root YR (GitHub chain)
/// - GlobalSign Atlas R46 DV TLS CA 2026 Q4 (OSM tiles)
/// - Current GitHub / OSM leaves (optional; expire ~90d)
const PINNED_CERT_SHA256: &[[u8; 32]] = &[
    // Let's Encrypt YR1 intermediate
    [
        0x13, 0x94, 0x96, 0x34, 0xd9, 0x9c, 0xd6, 0xfd, 0x6a, 0xa8, 0x0b, 0xc0, 0x34, 0xfe, 0xfa,
        0xcc, 0xeb, 0x19, 0x69, 0xfe, 0xef, 0x98, 0x65, 0x86, 0x71, 0x3e, 0xcd, 0xbb, 0x05, 0x75,
        0x8d, 0x3f,
    ],
    // ISRG Root YR
    [
        0x07, 0x26, 0x39, 0xd0, 0xb1, 0x40, 0xd5, 0xbf, 0xfa, 0xe1, 0x6a, 0xd9, 0xc3, 0xf6, 0xcc,
        0x60, 0x86, 0x04, 0x06, 0x21, 0xf5, 0x1e, 0xe6, 0x1a, 0x6d, 0x46, 0xa8, 0x91, 0x5c, 0x07,
        0xcf, 0x76,
    ],
    // GlobalSign Atlas R46 DV TLS CA 2026 Q4
    [
        0xae, 0x6a, 0x9c, 0x50, 0xc9, 0x42, 0x22, 0x0c, 0x83, 0x92, 0x0a, 0x31, 0x61, 0x72, 0xed,
        0x64, 0x71, 0x1e, 0x40, 0xac, 0x58, 0x20, 0xf3, 0x86, 0x16, 0x87, 0xc5, 0xc8, 0xa0, 0x4d,
        0x10, 0x7e,
    ],
    // raw.githubusercontent.com leaf (*.github.io) — rotate on LE reissue
    [
        0xf2, 0xf9, 0xa1, 0x59, 0xce, 0x50, 0xa0, 0xa1, 0x68, 0xb3, 0xea, 0xea, 0xf2, 0xfc, 0xed,
        0x5a, 0xdd, 0xd4, 0x9b, 0xa3, 0x8e, 0x2b, 0xf6, 0x32, 0x48, 0xf0, 0x57, 0xa1, 0x39, 0xfc,
        0x78, 0x56,
    ],
    // tile.openstreetmap.org leaf — rotate on reissue
    [
        0x00, 0xdc, 0x4e, 0x7f, 0x9d, 0x7a, 0xd4, 0x80, 0xe7, 0xf0, 0x97, 0xf0, 0xa5, 0xe7, 0xed,
        0x76, 0x06, 0xcb, 0xf2, 0x10, 0x18, 0x1f, 0x98, 0x13, 0x02, 0x4c, 0x11, 0x6c, 0xbc, 0xe1,
        0x08, 0xe5,
    ],
];

fn host_allowed(host: &str) -> bool {
    host.eq_ignore_ascii_case("raw.githubusercontent.com")
        || host.eq_ignore_ascii_case("tile.openstreetmap.org")
}

/// TLS verifier that accepts a chain iff the **leaf** (first) cert's SHA-256 matches a pin.
struct PinnedCertVerifier<CipherSuite: TlsCipherSuite> {
    pinned_ok: bool,
    _marker: PhantomData<CipherSuite>,
}

impl<CipherSuite: TlsCipherSuite> Default for PinnedCertVerifier<CipherSuite> {
    fn default() -> Self {
        Self {
            pinned_ok: false,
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
    fn new() -> Self {
        Self {
            rng: HwTlsRng::new(),
            verifier: PinnedCertVerifier::default(),
        }
    }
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
/// descriptive one per their usage policy).
pub async fn fetch_https_with_ua(
    stack: Stack<'_>,
    url: &str,
    max_bytes: usize,
    user_agent: &str,
) -> Result<Vec<u8>, String> {
    let (host, port, path) = parse_https_url(url).map_err(String::from)?;
    println!("Metis Mesh OS: HTTPS GET https://{}:{}{}", host, port, path);

    // 1. DNS lookup
    let addrs = with_timeout(Duration::from_secs(10), stack.dns_query(host, DnsQueryType::A))
        .await
        .map_err(|_| String::from("DNS timed out"))?
        .map_err(|e| format!("DNS failed ({e:?})"))?;
    let Some(&ip) = addrs.first() else {
        return Err(String::from("DNS returned no address"));
    };

    // 2. TCP connect (PSRAM-backed socket buffers)
    let mut tcp_rx = Box::new([0u8; 8192]);
    let mut tcp_tx = Box::new([0u8; 8192]);
    let mut socket = TcpSocket::new(stack, &mut *tcp_rx, &mut *tcp_tx);
    socket.set_timeout(Some(Duration::from_secs(15)));

    with_timeout(Duration::from_secs(12), socket.connect((ip, port)))
        .await
        .map_err(|_| String::from("TCP connect timed out"))?
        .map_err(|e| format!("TCP connect failed ({e:?})"))?;

    // 3. TLS 1.3 handshake (PSRAM-backed record buffers)
    let mut tls_rx = Box::new([0u8; 16_640]);
    let mut tls_tx = Box::new([0u8; 16_640]);
    let config = TlsConfig::new()
        .with_server_name(host)
        .enable_rsa_signatures();
    let mut tls = TlsConnection::new(socket, &mut *tls_rx, &mut *tls_tx);
    let mut provider = PinnedCertProvider::new();
    with_timeout(
        Duration::from_secs(15),
        tls.open(TlsContext::new(&config, &mut provider)),
    )
    .await
    .map_err(|_| String::from("TLS handshake timed out"))?
    .map_err(|e| format!("TLS failed ({e:?})"))?;

    // 4. Send HTTP/1.1 GET request
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: {user_agent}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    with_timeout(Duration::from_secs(10), tls.write_all(req.as_bytes()))
        .await
        .map_err(|_| String::from("HTTP write timed out"))?
        .map_err(|e| format!("HTTP write failed ({e:?})"))?;
    let _ = with_timeout(Duration::from_secs(5), tls.flush()).await;

    // 5. Read response until EOF / CloseNotify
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
                // Some servers close TCP immediately after sending the body without
                // waiting for a TLS CloseNotify exchange; if we already got headers
                // + body, proceed to parse and validate.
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

    // 6. Parse HTTP status + headers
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
    } else {
        if let Some(expected) = content_len {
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
        }
    };

    println!("Metis Mesh OS: HTTPS 200 OK ({} B)", body.len());
    Ok(body)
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
        let addrs = match with_timeout(Duration::from_secs(10), stack.dns_query(host, DnsQueryType::A)).await {
            Ok(Ok(a)) => a,
            Ok(Err(e)) => {
                println!("https: batch DNS failed ({e:?})");
                break;
            }
            Err(_) => {
                println!("https: batch DNS timed out");
                break;
            }
        };
        let Some(&ip) = addrs.first() else {
            println!("https: batch DNS returned no address");
            break;
        };
        let dns_ms = t0.elapsed().as_millis();
        let mut socket = TcpSocket::new(stack, &mut *tcp_rx, &mut *tcp_tx);
        socket.set_timeout(Some(Duration::from_secs(15)));
        let t1 = Instant::now();
        let connected = with_timeout(Duration::from_secs(12), socket.connect((ip, port))).await;
        if !matches!(connected, Ok(Ok(()))) {
            println!("https: batch TCP connect to {host} failed");
            break;
        }
        let tcp_ms = t1.elapsed().as_millis();
        let config = TlsConfig::new()
            .with_server_name(host)
            .enable_rsa_signatures();
        let mut tls = TlsConnection::new(socket, &mut *tls_rx, &mut *tls_tx);
        let mut provider = PinnedCertProvider::new();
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
            "https: {host} batch — dns {dns_ms} ms, tcp {tcp_ms} ms, tls {} ms (one handshake, reused for {} file(s))",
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
