//! The machines: who is up, waking the ones that sleep, and putting a worker
//! to sleep when it has had nothing to do for a while.

use std::collections::BTreeMap;
use std::net::UdpSocket;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::config::{Config, Node};

/// The tailnet name of a node: the host part of its SSH destination.
pub fn host(node: &Node) -> &str {
    node.ssh
        .rsplit_once('@')
        .map_or(node.ssh.as_str(), |(_, h)| h)
}

/// Answers a Tailscale ping right now.
pub fn awake(node: &Node) -> bool {
    Command::new("tailscale")
        .args(["ping", "--c", "1", "--timeout", "3s", host(node)])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The Wake-on-LAN magic packet: six 0xff, then the MAC sixteen times.
fn magic_packet(mac: &str) -> Result<Vec<u8>> {
    let bytes: Vec<u8> = mac
        .split([':', '-'])
        .map(|b| u8::from_str_radix(b, 16))
        .collect::<Result<_, _>>()
        .with_context(|| format!("not a MAC address: {mac:?}"))?;
    if bytes.len() != 6 {
        bail!("not a MAC address: {mac:?}");
    }
    let mut p = vec![0xff; 6];
    for _ in 0..16 {
        p.extend_from_slice(&bytes);
    }
    Ok(p)
}

pub fn send_wake(name: &str, node: &Node) -> Result<()> {
    let mac = node
        .mac
        .as_deref()
        .with_context(|| format!("{name} has no MAC address configured: it cannot be woken"))?;
    let packet = magic_packet(mac)?;
    let sock = UdpSocket::bind("0.0.0.0:0").context("opening a UDP socket")?;
    sock.set_broadcast(true)?;
    let to = node.broadcast.as_deref().unwrap_or("255.255.255.255");
    for port in [9, 7] {
        sock.send_to(&packet, (to, port))
            .with_context(|| format!("sending the magic packet to {to}"))?;
    }
    Ok(())
}

/// Wake `name` if it sleeps and wait until it answers. False on timeout.
pub fn wake_and_wait(name: &str, node: &Node, timeout: Duration) -> Result<bool> {
    if awake(node) {
        return Ok(true);
    }
    send_wake(name, node)?;
    eprintln!("hub: woke {name}, waiting for it");
    let start = Instant::now();
    while start.elapsed() < timeout {
        std::thread::sleep(Duration::from_secs(5));
        if awake(node) {
            return Ok(true);
        }
        // Magic packets are fire-and-forget: say it again now and then.
        if start.elapsed().as_secs() % 30 < 5 {
            let _ = send_wake(name, node);
        }
    }
    Ok(false)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TsStatus {
    #[serde(rename = "Self")]
    me: TsPeer,
    #[serde(default)]
    peer: BTreeMap<String, TsPeer>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TsPeer {
    host_name: String,
    #[serde(default)]
    #[serde(rename = "DNSName")]
    dns_name: String,
    #[serde(default)]
    online: bool,
}

/// Online as the tailnet sees it, by node name. Cheap: no pings.
fn tailnet_online() -> BTreeMap<String, bool> {
    let Ok(out) = Command::new("tailscale")
        .args(["status", "--json"])
        .output()
    else {
        return BTreeMap::new();
    };
    let Ok(st) = serde_json::from_slice::<TsStatus>(&out.stdout) else {
        return BTreeMap::new();
    };
    let mut m = BTreeMap::new();
    let mut put = |p: &TsPeer, online: bool| {
        let dns = p.dns_name.split('.').next().unwrap_or("").to_lowercase();
        m.insert(p.host_name.to_lowercase(), online);
        if !dns.is_empty() {
            m.insert(dns, online);
        }
    };
    put(&st.me, true);
    for p in st.peer.values() {
        put(p, p.online);
    }
    m
}

/// `hub nodes`: every machine, whether it is up, and its share of the queue.
pub fn list(cfg: &Config) -> Result<()> {
    let online = tailnet_online();
    let tasks = if cfg.is_hub() {
        crate::pueue::tasks().ok()
    } else {
        None
    };
    println!("{:<10} {:<8} {:<9} QUEUE", "NODE", "KIND", "STATE");
    for (name, node) in &cfg.nodes {
        let h = host(node).split('.').next().unwrap_or("").to_lowercase();
        let up = online.get(&h).copied();
        let state = match (up, node.sleeps) {
            (Some(true), _) => "up",
            (Some(false), true) => "asleep",
            (Some(false), false) => "offline",
            (None, _) => "unknown",
        };
        let mut role = String::new();
        if *name == cfg.hub {
            role.push_str("hub");
        }
        let queue = match (&node.queue, &tasks) {
            (Some(q), Some(t)) => {
                let (queued, running) = crate::pueue::load(t, &q.group);
                format!("{running} running, {queued} queued")
            }
            (Some(_), None) => "runs jobs".into(),
            (None, _) => "-".into(),
        };
        let kind = if role.is_empty() {
            node.kind.clone()
        } else {
            format!("{} ({role})", node.kind)
        };
        println!("{name:<10} {kind:<8} {state:<9} {queue}");
    }
    Ok(())
}

/// Why this machine is busy, or None when it may sleep.
fn busy(load_max: f64) -> Option<String> {
    // A queue job (`hub queue run`, or `mutq run` from the hub over SSH).
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for e in dir.flatten() {
            let Ok(cmd) = std::fs::read(e.path().join("cmdline")) else {
                continue;
            };
            let args: Vec<&[u8]> = cmd.split(|b| *b == 0).collect();
            let prog = args
                .first()
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .unwrap_or_default();
            let base = prog.rsplit('/').next().unwrap_or("");
            let ours = base.contains("mutq") || base.contains("hub");
            if ours && args.iter().any(|a| *a == b"run") {
                return Some("a queue job is running".into());
            }
        }
    }
    // nix-daemon forks one process per client: more than the listener is a
    // build or a copy in progress.
    let daemons = std::fs::read_dir("/proc")
        .map(|d| {
            d.flatten()
                .filter(|e| {
                    std::fs::read(e.path().join("comm"))
                        .is_ok_and(|c| c.trim_ascii_end() == b"nix-daemon")
                })
                .count()
        })
        .unwrap_or(0);
    if daemons > 1 {
        return Some("Nix is building or copying".into());
    }
    // Someone is logged in (Tailscale SSH sessions included).
    if let Ok(out) = Command::new("who").output()
        && !String::from_utf8_lossy(&out.stdout).trim().is_empty()
    {
        return Some("someone is logged in".into());
    }
    // Anything else working hard.
    if let Ok(l) = std::fs::read_to_string("/proc/loadavg")
        && let Some(Ok(one)) = l.split_whitespace().next().map(str::parse::<f64>)
        && one > load_max
    {
        return Some(format!("load {one:.2}"));
    }
    None
}

fn uptime() -> Duration {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .map_or(Duration::ZERO, Duration::from_secs_f64)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `hub idle`, from a timer on a worker: suspend once it has been idle for
/// `after`. Idle since when is kept in `state`; any busy check resets it.
pub fn idle(state: &Path, after: Duration, load_max: f64, suspend: bool) -> Result<()> {
    if let Some(why) = busy(load_max) {
        let _ = std::fs::remove_file(state);
        println!("busy: {why}");
        return Ok(());
    }
    let since = std::fs::read_to_string(state)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    let since = match since {
        Some(s) => s,
        None => {
            std::fs::write(state, now().to_string())
                .with_context(|| format!("writing {}", state.display()))?;
            println!("idle from now");
            return Ok(());
        }
    };
    let idle_for = Duration::from_secs(now().saturating_sub(since));
    if idle_for < after || uptime() < after {
        println!("idle for {}m", idle_for.as_secs() / 60);
        return Ok(());
    }
    let _ = std::fs::remove_file(state);
    if !suspend {
        println!("idle for {}m: would suspend", idle_for.as_secs() / 60);
        return Ok(());
    }
    println!("idle for {}m: suspending", idle_for.as_secs() / 60);
    let s = Command::new("systemctl")
        .arg("suspend")
        .status()
        .context("running systemctl")?;
    if !s.success() {
        bail!("systemctl suspend failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic() {
        let p = magic_packet("AA:bb:cc:dd:ee:01").unwrap();
        assert_eq!(p.len(), 102);
        assert_eq!(&p[..6], &[0xff; 6]);
        assert_eq!(&p[6..12], &[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01]);
        assert_eq!(&p[96..], &[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01]);
        assert!(magic_packet("aa-bb-cc-dd-ee-ff").is_ok());
        for bad in ["", "aa:bb", "aa:bb:cc:dd:ee:gg", "aa:bb:cc:dd:ee:ff:00"] {
            assert!(magic_packet(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn host_part() {
        let n = Node {
            ssh: "desu@worker".into(),
            ..Node::default()
        };
        assert_eq!(host(&n), "worker");
        let n = Node {
            ssh: "desu.taile365fb.ts.net".into(),
            ..Node::default()
        };
        assert_eq!(host(&n), "desu.taile365fb.ts.net");
    }

    #[test]
    fn idle_clock() {
        let dir = std::env::temp_dir().join(format!("hub-idle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("idle-since");
        // Load ceiling far above anything a test machine reaches; the other
        // checks (who, nix-daemon) may still call it busy, which resets.
        idle(&state, Duration::from_secs(3600), 1e9, false).unwrap();
        if state.exists() {
            std::fs::write(&state, (now() - 7200).to_string()).unwrap();
            idle(&state, Duration::from_secs(3600), 1e9, false).unwrap();
            // Long enough (if the test machine has been up an hour): cleared.
            if uptime() > Duration::from_secs(3600) {
                assert!(!state.exists());
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
