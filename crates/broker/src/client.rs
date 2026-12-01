//! Lightweight blocking HTTP-over-UDS / HTTP-over-TCP client for `maestro-brokerd`.
//! Uses only `std::os::unix::net::UnixStream` and `std::net::TcpStream` with bounded timeouts
//! so CLI subcommands and War-Room views fail closed fast when `maestro-brokerd` is unreachable.

use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

const IO_TIMEOUT: Duration = Duration::from_secs(2);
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
    let req = if let Some(ref p) = payload {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{p}",
            p.len()
        )
    } else {
        format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    };

    let raw = if let Some(sock_path) = broker_url.strip_prefix("unix://") {
        let p = expand_tilde(sock_path);
        let mut s = UnixStream::connect(&p).map_err(|e| format!("broker socket {} unreachable: {e}", p.display()))?;
        let _ = s.set_read_timeout(Some(IO_TIMEOUT));
        let _ = s.set_write_timeout(Some(IO_TIMEOUT));
        s.write_all(req.as_bytes()).map_err(|e| format!("broker write failed: {e}"))?;
        read_bounded(&mut s)?
    } else if let Some(host_port) = broker_url.strip_prefix("http://") {
        let addr = host_port.trim_end_matches('/');
        let mut s = TcpStream::connect(addr).map_err(|e| format!("broker tcp {addr} unreachable: {e}"))?;
        let _ = s.set_read_timeout(Some(IO_TIMEOUT));
        let _ = s.set_write_timeout(Some(IO_TIMEOUT));
        s.write_all(req.as_bytes()).map_err(|e| format!("broker write failed: {e}"))?;
        read_bounded(&mut s)?
    } else {
        return Err(format!("unsupported broker URL {broker_url:?} (expected unix://... or http://...)"));
    };

    let text = String::from_utf8(raw).map_err(|e| format!("broker non-UTF8 response: {e}"))?;
    let (head, body_raw) =
        text.split_once("\r\n\r\n").ok_or_else(|| "malformed HTTP response from broker".to_string())?;
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| "missing HTTP status line from broker".to_string())?;
    let is_chunked = head.lines().any(|l| {
        l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked")
    });
    let body_str = if is_chunked { decode_chunked(body_raw)? } else { body_raw.trim().to_string() };
    let val: Value = serde_json::from_str(&body_str).map_err(|e| format!("broker invalid JSON: {e}"))?;
    Ok((status, val))
}

fn read_bounded(r: &mut dyn Read) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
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

fn decode_chunked(mut s: &str) -> Result<String, String> {
    let mut out = String::new();
    while let Some((len_hex, rest)) = s.split_once("\r\n") {
        let len = usize::from_str_radix(len_hex.trim(), 16).map_err(|e| format!("invalid chunk length: {e}"))?;
        if len == 0 {
            break;
        }
        if rest.len() < len {
            return Err("truncated chunked response".into());
        }
        out.push_str(&rest[..len]);
        s = rest[len..].strip_prefix("\r\n").unwrap_or(&rest[len..]);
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
