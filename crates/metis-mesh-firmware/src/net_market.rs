//! Minimal on-demand HTTPS GET client for Metis Market over `embassy-net` + `embedded-tls`.
//!
//! All large TCP and TLS 1.3 record buffers are heap-allocated (PSRAM) only for the
//! duration of an active request and freed immediately afterward, so idle RAM usage is 0 B.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use embassy_net::dns::DnsQueryType;
use embassy_net::tcp::TcpSocket;
use embassy_net::Stack;
use embassy_time::{Duration, with_timeout};
use embedded_io_async::Write;
use embedded_tls::{Aes128GcmSha256, TlsConfig, TlsConnection, TlsContext, UnsecureProvider};
use esp_hal::rng::Rng;
use esp_println::println;

/// Maximum downloaded body size (128 KiB — plenty for `catalog.json` and `.MAP` bundles).
pub const MAX_MARKET_DOWNLOAD_BYTES: usize = 128 * 1024;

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
    let mut tcp_rx = Box::new([0u8; 4096]);
    let mut tcp_tx = Box::new([0u8; 4096]);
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
    with_timeout(
        Duration::from_secs(15),
        tls.open(TlsContext::new(
            &config,
            UnsecureProvider::new::<Aes128GcmSha256>(HwTlsRng::new()),
        )),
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
    let mut chunk = [0u8; 1024];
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
