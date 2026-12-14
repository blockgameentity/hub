//! Just enough HTTP for the tailnet: `hub serve` on the hub, and the clients
//! that talk to it and to ntfy. Plain HTTP/1.0 with Content-Length; WireGuard
//! (Tailscale) is the transport security. No TLS, no chunking, no keep-alive.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::time::Duration;

use anyhow::{Context, Result, bail};

/// Biggest request or response body either side accepts.
pub const MAX_BODY: usize = 64 << 20;

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// `http://host[:port]/path` -> (host, port, path).
fn split_url(url: &str) -> Result<(String, u16, String)> {
    let rest = url
        .strip_prefix("http://")
        .with_context(|| format!("not an http:// URL: {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().with_context(|| format!("bad port in {url}"))?),
        None => (authority, 80),
    };
    if host.is_empty() {
        bail!("no host in {url}");
    }
    Ok((host.to_owned(), port, path.to_owned()))
}

pub fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout: Duration,
) -> Result<Response> {
    let (host, port, path) = split_url(url)?;
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .with_context(|| format!("resolving {host}"))?
        .next()
        .with_context(|| format!("{host} has no address"))?;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .with_context(|| format!("connecting to {host}:{port}"))?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(Duration::from_secs(60)))?;
    let mut head = format!(
        "{method} {path} HTTP/1.0\r\nHost: {host}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        if k.contains(['\r', '\n', ':']) || v.contains(['\r', '\n']) {
            bail!("bad header {k:?}");
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes())?;
    s.write_all(body)?;
    let mut r = BufReader::new(s);
    let (status, headers) = read_head(&mut r).with_context(|| format!("reading {url}"))?;
    let length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok());
    let mut body = Vec::new();
    match length {
        Some(n) if n > MAX_BODY => bail!("response from {url} is too big"),
        // Exactly that much: a server that keeps the connection open is fine.
        Some(n) => {
            body.resize(n, 0);
            r.read_exact(&mut body)
                .with_context(|| format!("reading the body of {url}"))?;
        }
        None => {
            r.take(MAX_BODY as u64 + 1).read_to_end(&mut body)?;
            if body.len() > MAX_BODY {
                bail!("response from {url} is too big");
            }
        }
    }
    Ok(Response {
        status: status
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .with_context(|| format!("bad status line {status:?}"))?,
        headers,
        body,
    })
}

/// The first line and the headers, up to the blank line.
fn read_head(r: &mut impl BufRead) -> Result<(String, Vec<(String, String)>)> {
    let mut first = String::new();
    let mut total = r.read_line(&mut first)?;
    if total == 0 {
        bail!("connection closed before a response");
    }
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let n = r.read_line(&mut line)?;
        total += n;
        if total > 64 << 10 {
            bail!("headers too long");
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if n == 0 || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    Ok((first.trim_end().to_owned(), headers))
}

pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Serve `handle` on `listen`, one thread per connection.
pub fn serve<F>(listen: &str, handle: F) -> Result<()>
where
    F: Fn(&Request) -> (u16, String, Vec<u8>) + Send + Sync + 'static,
{
    let listener = TcpListener::bind(listen).with_context(|| format!("listening on {listen}"))?;
    eprintln!("hub: serving on {listen}");
    let handle = std::sync::Arc::new(handle);
    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        let handle = handle.clone();
        std::thread::spawn(move || {
            if let Err(e) = one(conn, &*handle) {
                eprintln!("hub: {e:#}");
            }
        });
    }
    Ok(())
}

fn one<F>(conn: TcpStream, handle: &F) -> Result<()>
where
    F: Fn(&Request) -> (u16, String, Vec<u8>),
{
    conn.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut r = BufReader::new(conn.try_clone()?);
    let (first, headers) = read_head(&mut r)?;
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("/").to_owned();
    let len: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let (status, ctype, body) = if len > MAX_BODY {
        (413, "text/plain".into(), b"too big\n".to_vec())
    } else {
        let mut body = vec![0; len];
        r.read_exact(&mut body)?;
        handle(&Request {
            method,
            path,
            headers,
            body,
        })
    };
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        504 => "Gateway Timeout",
        _ => "Error",
    };
    let mut w = conn;
    write!(
        w,
        "HTTP/1.0 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    w.write_all(&body)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(
            split_url("http://desu.ts.net:7480/wake/worker").unwrap(),
            ("desu.ts.net".into(), 7480, "/wake/worker".into())
        );
        assert_eq!(split_url("http://h").unwrap(), ("h".into(), 80, "/".into()));
        assert!(split_url("https://h/").is_err());
        assert!(split_url("http://:80/").is_err());
    }

    #[test]
    fn round_trip() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        let listen = addr.to_string();
        std::thread::spawn(move || {
            serve(&listen, |req| {
                let mut body = format!("{} {} ", req.method, req.path).into_bytes();
                body.extend_from_slice(&req.body);
                (200, req.header("content-type").unwrap_or("x").into(), body)
            })
            .unwrap()
        });
        let url = format!("http://{addr}/clip");
        let mut resp = None;
        for _ in 0..50 {
            if let Ok(r) = request(
                "PUT",
                &url,
                &[("Content-Type", "text/plain")],
                b"hi",
                Duration::from_secs(5),
            ) {
                resp = Some(r);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let resp = resp.expect("server never answered");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("content-type"), Some("text/plain"));
        assert_eq!(resp.body, b"PUT /clip hi");
    }
}
