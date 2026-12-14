//! `hub serve`: the hub's little daemon on the tailnet. It does what other
//! machines would otherwise need a Tailscale SSH login for, so that root
//! services and hotkeys can use it too:
//!
//!   POST /wake/NODE[?timeout=S]   wake a node, answer once it is up
//!   PUT  /clip                    the shared clipboard (body + Content-Type)
//!   GET  /clip
//!   POST /notify                  publish to ntfy (JSON), with the hub's token
//!   PUT  /capacity/NODE           a machine's free threads for builds (JSON)
//!   GET  /capacity                every machine's, with their age
//!   GET  /health
//!
//! It listens on the tailnet only (the firewall opens its port on tailscale0);
//! the tailnet is the authentication. /notify passes the body to ntfy
//! ($HUB_NTFY_URL, default http://127.0.0.1:2585/) with the publishing token
//! from $HUB_NTFY_TOKEN_FILE, so no other machine needs the token.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::capacity::Board;
use crate::config::Config;
use crate::{http, nodes};

/// Where the shared clipboard lives on the hub.
pub fn clip_dir() -> PathBuf {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::util::home().join(".local/state"));
    state.join("hub/clip")
}

pub fn clip_store(mime: &str, data: &[u8]) -> Result<()> {
    let dir = clip_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    for (name, bytes) in [("data", data), ("type", mime.as_bytes())] {
        let tmp = dir.join(format!(".{name}.new"));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, dir.join(name))?;
    }
    Ok(())
}

pub fn clip_load() -> Result<Option<(String, Vec<u8>)>> {
    let dir = clip_dir();
    let Ok(data) = std::fs::read(dir.join("data")) else {
        return Ok(None);
    };
    let mime = std::fs::read_to_string(dir.join("type")).unwrap_or_else(|_| "text/plain".into());
    Ok(Some((mime.trim().to_owned(), data)))
}

/// Pass a JSON publish on to ntfy, adding the token.
fn relay_notify(body: &[u8]) -> Result<(u16, Vec<u8>)> {
    serde_json::from_slice::<serde_json::Value>(body).context("the body is not JSON")?;
    let url = std::env::var("HUB_NTFY_URL").unwrap_or_else(|_| "http://127.0.0.1:2585/".into());
    let token_file = std::env::var_os("HUB_NTFY_TOKEN_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::util::home().join(".config/hub/ntfy.token"));
    let token = std::fs::read_to_string(&token_file)
        .with_context(|| format!("reading {}", token_file.display()))?;
    let auth = format!("Bearer {}", token.trim());
    let r = http::request(
        "POST",
        &url,
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &auth),
        ],
        body,
        Duration::from_secs(20),
    )?;
    Ok((r.status, r.body))
}

fn text(status: u16, msg: impl Into<String>) -> (u16, String, Vec<u8>) {
    let mut b = msg.into().into_bytes();
    b.push(b'\n');
    (status, "text/plain; charset=utf-8".into(), b)
}

fn handle(cfg: &Config, board: &Board, req: &http::Request) -> (u16, String, Vec<u8>) {
    let (path, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
    match (req.method.as_str(), path) {
        ("GET", "/health") => text(200, "ok"),
        ("GET", "/capacity") => (200, "application/json".into(), board.json()),
        ("PUT", p) if p.starts_with("/capacity/") => {
            let name = &p["/capacity/".len()..];
            if cfg.node(name).is_err() {
                return text(404, format!("no node {name:?}"));
            }
            match board.put(name, &req.body) {
                Ok(()) => text(200, "ok"),
                Err(e) => text(400, format!("{e:#}")),
            }
        }
        ("POST", "/notify") => match relay_notify(&req.body) {
            Ok((status, body)) => (status, "application/json".into(), body),
            Err(e) => text(502, format!("{e:#}")),
        },
        ("GET", "/clip") => match clip_load() {
            Ok(Some((mime, data))) => (200, mime, data),
            Ok(None) => text(404, "the clipboard is empty"),
            Err(e) => text(500, format!("{e:#}")),
        },
        ("PUT", "/clip") => {
            let mime = req.header("content-type").unwrap_or("text/plain");
            match clip_store(mime, &req.body) {
                Ok(()) => text(200, format!("stored {} bytes of {mime}", req.body.len())),
                Err(e) => text(500, format!("{e:#}")),
            }
        }
        ("POST", p) if p.starts_with("/wake/") => {
            let name = &p["/wake/".len()..];
            let Ok(node) = cfg.node(name) else {
                return text(404, format!("no node {name:?}"));
            };
            let timeout = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("timeout="))
                .and_then(|t| t.parse().ok())
                .unwrap_or(300u64)
                .min(900);
            match nodes::wake_and_wait(name, node, Duration::from_secs(timeout)) {
                Ok(true) => text(200, format!("{name} is up")),
                Ok(false) => text(504, format!("{name} did not come up within {timeout}s")),
                Err(e) => text(500, format!("{e:#}")),
            }
        }
        (_, "/clip" | "/health" | "/notify" | "/capacity") => text(405, "method not allowed"),
        _ => text(404, "not found"),
    }
}

pub fn run(cfg: &Config, listen: &str) -> Result<()> {
    let cfg = Arc::new(cfg.clone());
    let board = Arc::new(Board::default());
    http::serve(listen, move |req| handle(&cfg, &board, req))
}
