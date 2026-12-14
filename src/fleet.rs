//! The commands that make the machines feel like one: wake, the shared
//! clipboard, sending files, notifications and every machine's logs.

use std::io::{Read, Write};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::config::Config;
use crate::util::shell_quote;
use crate::{http, nodes, serve};

fn serve_url(cfg: &Config) -> Option<&str> {
    cfg.services
        .serve
        .as_deref()
        .map(|u| u.trim_end_matches('/'))
}

/// Wake `name` (through the hub) and wait until it answers.
pub fn wake(cfg: &Config, name: &str, timeout: u64) -> Result<()> {
    let node = cfg.node(name)?;
    if cfg.is_hub() {
        if nodes::wake_and_wait(name, node, Duration::from_secs(timeout))? {
            return Ok(());
        }
        bail!("{name} did not come up within {timeout}s");
    }
    if nodes::awake(node) {
        return Ok(());
    }
    match serve_url(cfg) {
        Some(url) => {
            let r = http::request(
                "POST",
                &format!("{url}/wake/{name}?timeout={timeout}"),
                &[],
                &[],
                Duration::from_secs(timeout + 30),
            )?;
            if r.status != 200 {
                bail!("{}", String::from_utf8_lossy(&r.body).trim());
            }
            Ok(())
        }
        None => {
            let code = crate::forward(
                &cfg.hub_node().ssh,
                "hub",
                &[
                    "wake".into(),
                    name.into(),
                    "--timeout".into(),
                    timeout.to_string(),
                ],
                false,
            )?;
            if code != ExitCode::SUCCESS {
                bail!("waking {name} failed");
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------- clipboard

/// What is on this machine's own clipboard: (mime type, bytes).
fn local_clipboard() -> Result<(String, Vec<u8>)> {
    if cfg!(target_os = "macos") {
        let out = Command::new("pbpaste")
            .output()
            .context("running pbpaste")?;
        return Ok(("text/plain;charset=utf-8".into(), out.stdout));
    }
    let types = crate::util::output(Command::new("wl-paste").arg("--list-types"))
        .context("reading the clipboard (wl-paste)")?;
    let types: Vec<&str> = types.lines().collect();
    let pick = [
        "image/png",
        "text/plain;charset=utf-8",
        "text/plain",
        "UTF8_STRING",
    ]
    .into_iter()
    .find(|t| types.contains(t))
    .or_else(|| types.first().copied())
    .context("the clipboard is empty")?;
    let out = Command::new("wl-paste")
        .args(["--no-newline", "--type", pick])
        .output()
        .context("running wl-paste")?;
    if !out.status.success() {
        bail!("wl-paste failed");
    }
    let mime = if pick == "UTF8_STRING" {
        "text/plain;charset=utf-8"
    } else {
        pick
    };
    Ok((mime.to_owned(), out.stdout))
}

fn set_local_clipboard(mime: &str, data: &[u8]) -> Result<()> {
    let mut cmd = if cfg!(target_os = "macos") {
        Command::new("pbcopy")
    } else {
        let mut c = Command::new("wl-copy");
        c.args(["--type", mime]);
        c
    };
    let mut child = cmd
        .stdin(Stdio::piped())
        .spawn()
        .context("starting the clipboard tool")?;
    child.stdin.take().unwrap().write_all(data)?;
    if !child.wait()?.success() {
        bail!("setting the clipboard failed");
    }
    Ok(())
}

fn short(mime: &str, data: &[u8]) -> String {
    let size = if data.len() >= 1 << 20 {
        format!("{:.1} MiB", data.len() as f64 / (1 << 20) as f64)
    } else if data.len() >= 1 << 10 {
        format!("{:.1} KiB", data.len() as f64 / 1024.0)
    } else {
        format!("{} bytes", data.len())
    };
    if mime.starts_with("text/") {
        let t = String::from_utf8_lossy(data);
        let line = t.lines().next().unwrap_or("");
        let cut: String = line.chars().take(60).collect();
        let more = if cut.len() < t.trim_end().len() {
            "…"
        } else {
            ""
        };
        format!("{cut}{more} ({size})")
    } else {
        format!("{mime}, {size}")
    }
}

/// `hub clip copy`: this machine's clipboard (or stdin, with `-`) becomes the
/// shared one.
pub fn clip_copy(cfg: &Config, from_stdin: bool, mime: Option<&str>) -> Result<()> {
    let (mime, data) = if from_stdin {
        let mut data = Vec::new();
        std::io::stdin().read_to_end(&mut data)?;
        (mime.unwrap_or("text/plain;charset=utf-8").to_owned(), data)
    } else {
        local_clipboard()?
    };
    if data.len() > http::MAX_BODY {
        bail!("too big for the shared clipboard ({} bytes)", data.len());
    }
    if cfg.is_hub() {
        serve::clip_store(&mime, &data)?;
    } else {
        let url = serve_url(cfg).context("no `hub serve` address in $HUB_CONFIG")?;
        let r = http::request(
            "PUT",
            &format!("{url}/clip"),
            &[("Content-Type", &mime)],
            &data,
            Duration::from_secs(60),
        )?;
        if r.status != 200 {
            bail!("{}", String::from_utf8_lossy(&r.body).trim());
        }
    }
    eprintln!("shared: {}", short(&mime, &data));
    Ok(())
}

fn clip_fetch(cfg: &Config) -> Result<(String, Vec<u8>)> {
    if cfg.is_hub() {
        return serve::clip_load()?.context("the shared clipboard is empty");
    }
    let url = serve_url(cfg).context("no `hub serve` address in $HUB_CONFIG")?;
    let r = http::request(
        "GET",
        &format!("{url}/clip"),
        &[],
        &[],
        Duration::from_secs(60),
    )?;
    if r.status != 200 {
        bail!("{}", String::from_utf8_lossy(&r.body).trim());
    }
    let mime = r.header("content-type").unwrap_or("text/plain").to_owned();
    Ok((mime, r.body))
}

/// `hub clip paste`: the shared clipboard becomes this machine's (or goes to
/// stdout, with `-`).
pub fn clip_paste(cfg: &Config, to_stdout: bool) -> Result<()> {
    let (mime, data) = clip_fetch(cfg)?;
    if to_stdout {
        std::io::stdout().write_all(&data)?;
    } else {
        set_local_clipboard(&mime, &data)?;
        eprintln!("pasted: {}", short(&mime, &data));
    }
    Ok(())
}

pub fn clip_show(cfg: &Config) -> Result<()> {
    let (mime, data) = clip_fetch(cfg)?;
    println!("{}", short(&mime, &data));
    Ok(())
}

// ---------------------------------------------------------------- send

/// `hub send FILE... [--to NODE]`: Taildrop to a machine, or with no machine
/// a link on i.desu.re (zipline-upload copies it).
pub fn send(cfg: &Config, files: &[String], to: Option<&str>) -> Result<()> {
    for f in files {
        if !std::path::Path::new(f).exists() {
            bail!("{f}: no such file");
        }
    }
    match to {
        Some(name) => {
            let node = cfg.node(name)?;
            if node.sleeps {
                wake(cfg, name, 300)?;
            }
            crate::util::run(
                Command::new("tailscale")
                    .args(["file", "cp"])
                    .args(files)
                    .arg(format!("{}:", nodes::host(node))),
            )?;
            eprintln!("sent to {name} (it lands in ~/Downloads there)");
            Ok(())
        }
        None => crate::util::run(Command::new("zipline-upload").args(files)),
    }
}

// ---------------------------------------------------------------- notify

/// Publish to ntfy through its tailnet entrance (no token needed there).
pub fn notify(
    cfg: &Config,
    topic: &str,
    title: &str,
    message: &str,
    priority: u8,
    tags: &[&str],
) -> Result<()> {
    let url = cfg
        .services
        .notify
        .as_deref()
        .context("no ntfy address in $HUB_CONFIG")?;
    let body = serde_json::json!({
        "topic": topic,
        "title": title,
        "message": message,
        "priority": priority.clamp(1, 5),
        "tags": tags,
    });
    let r = http::request(
        "POST",
        url,
        &[("Content-Type", "application/json")],
        body.to_string().as_bytes(),
        Duration::from_secs(20),
    )?;
    if r.status != 200 {
        bail!(
            "ntfy answered {}: {}",
            r.status,
            String::from_utf8_lossy(&r.body).trim()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------- logs

pub struct LogArgs<'a> {
    pub follow: bool,
    pub lines: Option<u32>,
    pub unit: Option<&'a str>,
    pub boot: bool,
    pub since: Option<&'a str>,
    pub priority: Option<&'a str>,
    pub grep: Option<&'a str>,
    pub rest: &'a [String],
}

impl LogArgs<'_> {
    fn journalctl_args(&self) -> Vec<String> {
        let mut a = Vec::new();
        if self.follow {
            a.push("--follow".into());
        }
        if let Some(n) = self.lines {
            a.push(format!("--lines={n}"));
        } else if !self.follow && self.since.is_none() && !self.boot {
            a.push("--lines=200".into());
        }
        if let Some(u) = self.unit {
            a.push(format!("--unit={u}"));
        }
        if self.boot {
            a.push("--boot".into());
        }
        if let Some(s) = self.since {
            a.push(format!("--since={s}"));
        }
        if let Some(p) = self.priority {
            a.push(format!("--priority={p}"));
        }
        if let Some(g) = self.grep {
            a.push(format!("--grep={g}"));
        }
        a.extend(self.rest.iter().cloned());
        a
    }

    fn hub_args(&self, node: &str) -> Vec<String> {
        let mut a = vec!["logs".into(), node.into()];
        if self.follow {
            a.push("-f".into());
        }
        if let Some(n) = self.lines {
            a.push(format!("-n{n}"));
        }
        if let Some(u) = self.unit {
            a.push(format!("--unit={u}"));
        }
        if self.boot {
            a.push("-b".into());
        }
        if let Some(s) = self.since {
            a.push(format!("--since={s}"));
        }
        if let Some(p) = self.priority {
            a.push(format!("--priority={p}"));
        }
        if let Some(g) = self.grep {
            a.push(format!("--grep={g}"));
        }
        if !self.rest.is_empty() {
            a.push("--".into());
            a.extend(self.rest.iter().cloned());
        }
        a
    }
}

/// Where the hub keeps the other machines' journals (systemd-journal-remote).
const REMOTE_JOURNALS: &str = "/var/log/journal/remote";

/// `hub logs NODE`: that machine's journal. Its own, read here; the others'
/// are collected on the hub, so they can be read even while it is off.
pub fn logs(cfg: &Config, node: &str, args: &LogArgs) -> Result<ExitCode> {
    cfg.node(node)?;
    let mut j = Command::new("journalctl");
    if node == cfg.me {
        j.args(args.journalctl_args());
    } else if cfg.is_hub() {
        j.arg(format!("--directory={REMOTE_JOURNALS}"))
            .arg(format!("_HOSTNAME={node}"))
            .args(args.journalctl_args());
    } else {
        let quoted: Vec<String> = args.hub_args(node).iter().map(|a| shell_quote(a)).collect();
        return crate::forward(&cfg.hub_node().ssh, "hub", &quoted, true);
    }
    let st = j.status().context("running journalctl")?;
    Ok(crate::exit_code(st))
}
