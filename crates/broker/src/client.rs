//! Lightweight blocking HTTP-over-UDS / HTTP-over-TCP client for `maestro-brokerd`.
//! Uses only `std::os::unix::net::UnixStream` and `std::net::TcpStream` with bounded connect and
//! total-request deadlines, plus byte-safe chunked transfer decoding.

use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const IO_TIMEOUT: Duration = Duration::from_secs(2);
const TOTAL_DEADLINE: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: usize = 128 << 10;

/// Resolves the default `maestro-brokerd` URL (`MAESTRO_BROKER_URL` or `unix://$HOME/.broomva/state/broker.sock`).
pub fn default_broker_url() -> String {
    if let Ok(u) = std::env::var("MAESTRO_BROKER_URL")
        && !u.trim().is_empty()
    {
        return u.trim().to_string();
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    format!("unix://{home}/.broomva/state/broker.sock")
}

/// Sends an HTTP/1.1 JSON request to `broker_url` (`unix:///path/to/broker.sock` or
/// `http://host:port`) and returns `(http_status, parsed_json)`.
pub fn request_json(broker_url: &str, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value), String> {
    let payload = body.map(|b| serde_json::to_string(b).map_err(|e| e.to_string())).transpose()?;
    let auth_header = std::env::var("MAESTRO_BROKER_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty())
        .map(|t| format!("Authorization: Bearer {}\r\n", t.trim()))
        .unwrap_or_default();
    let req = if let Some(ref p) = payload {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth_header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{p}",
            p.len()
        )
    } else {
        format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth_header}Connection: close\r\n\r\n")
    };

    let deadline = Instant::now() + TOTAL_DEADLINE;
    let raw = if let Some(sock_path) = broker_url.strip_prefix("unix://") {
        let p = expand_tilde(sock_path);
        let mut s = UnixStream::connect(&p).map_err(|e| format!("broker socket {} unreachable: {e}", p.display()))?;
        let _ = s.set_read_timeout(Some(IO_TIMEOUT));
        let _ = s.set_write_timeout(Some(IO_TIMEOUT));
        s.write_all(req.as_bytes()).map_err(|e| format!("broker write failed: {e}"))?;
        read_bounded(&mut s, deadline)?
    } else if let Some(host_port) = broker_url.strip_prefix("http://") {
        let addr_str = host_port.trim_end_matches('/');
        let addr = addr_str
            .to_socket_addrs()
            .map_err(|e| format!("broker tcp {addr_str} resolve failed: {e}"))?
            .next()
            .ok_or_else(|| format!("broker tcp {addr_str} resolved to no address"))?;
        let mut s =
            TcpStream::connect_timeout(&addr, IO_TIMEOUT).map_err(|e| format!("broker tcp {addr} unreachable: {e}"))?;
        let _ = s.set_read_timeout(Some(IO_TIMEOUT));
        let _ = s.set_write_timeout(Some(IO_TIMEOUT));
        s.write_all(req.as_bytes()).map_err(|e| format!("broker write failed: {e}"))?;
        read_bounded(&mut s, deadline)?
    } else {
        return Err(format!("unsupported broker URL {broker_url:?} (expected unix://... or http://...)"));
    };

    let sep = b"\r\n\r\n";
    let split_idx = raw
        .windows(sep.len())
        .position(|w| w == sep)
        .ok_or_else(|| "malformed HTTP response from broker".to_string())?;
    let head = std::str::from_utf8(&raw[..split_idx]).map_err(|e| format!("broker non-UTF8 headers: {e}"))?;
    let body_bytes = &raw[split_idx + sep.len()..];

    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| "missing HTTP status line from broker".to_string())?;
    let is_chunked = head.lines().any(|l| {
        l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked")
    });
    let decoded_bytes = if is_chunked { decode_chunked_bytes(body_bytes)? } else { body_bytes.to_vec() };
    let body_str = String::from_utf8(decoded_bytes).map_err(|e| format!("broker non-UTF8 body: {e}"))?;
    let val: Value = serde_json::from_str(body_str.trim()).map_err(|e| format!("broker invalid JSON: {e}"))?;
    Ok((status, val))
}

fn read_bounded(r: &mut dyn Read, deadline: Instant) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if Instant::now() > deadline {
            return Err("broker response exceeded total deadline".into());
        }
        let n = r.read(&mut buf).map_err(|e| format!("broker read failed: {e}"))?;
        if n == 0 {
            break;
        }
        if out.len() + n > MAX_RESPONSE_BYTES {
            return Err(format!("broker response exceeded {MAX_RESPONSE_BYTES} bytes"));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

/// Byte-safe HTTP/1.1 chunked transfer decoder (handles `;ext` chunk extensions and multi-byte
/// UTF-8 sequences split across chunk boundaries without ever panicking).
pub fn decode_chunked_bytes(mut raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(pos) = raw.windows(2).position(|w| w == b"\r\n") {
        let len_line = std::str::from_utf8(&raw[..pos]).map_err(|e| format!("non-UTF8 chunk header: {e}"))?;
        let len_hex = len_line.split(';').next().unwrap_or("").trim();
        let len = usize::from_str_radix(len_hex, 16).map_err(|e| format!("invalid chunk length {len_hex:?}: {e}"))?;
        let rest = &raw[pos + 2..];
        if len == 0 {
            break;
        }
        if rest.len() < len {
            return Err("truncated chunked response".into());
        }
        out.extend_from_slice(&rest[..len]);
        raw = rest[len..].strip_prefix(b"\r\n").unwrap_or(&rest[len..]);
    }
    Ok(out)
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}
