//! `hub join`: once per machine, after the hub's setup made its secrets.
//!
//! The hub keeps them in ~/hub-handoff (its user's home: only that user, over
//! Tailscale SSH, reads them): `all/` for every machine, `HOST/` for one.
//!
//!   attic.token            this machine's push token for the private cache
//!   sccache-server.token   for a machine that runs a build server
//!   sccache-client.token   to send builds to the scheduler
//!   atuin.user, atuin.password, atuin.key   the shared shell history
//!   hub-builder.key        SSH key for Nix builds on the other machines
//!   registry.user, registry.token   podman's push login (the image builder)
//!
//! The root-only ones land in /var/lib/secrets (one sudo), the rest in this
//! user's config. Running it again is harmless.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::config::Config;
use crate::util;

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() < 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && !s.starts_with('.')
}

/// On the hub: this machine's secrets as JSON (`hub handoff HOST`).
pub fn handoff(host: &str) -> Result<BTreeMap<String, String>> {
    if !valid_name(host) {
        bail!("bad host name {host:?}");
    }
    let base = util::home().join("hub-handoff");
    let mut files = BTreeMap::new();
    for dir in [base.join("all"), base.join(host)] {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if valid_name(&name) && e.path().is_file() {
                let v = std::fs::read_to_string(e.path())
                    .with_context(|| format!("reading {}", e.path().display()))?;
                files.insert(name, v.trim().to_owned());
            }
        }
    }
    Ok(files)
}

fn fetch(cfg: &Config) -> Result<BTreeMap<String, String>> {
    if cfg.is_hub() {
        return handoff(&cfg.me);
    }
    let out = Command::new("ssh")
        .arg(&cfg.hub_node().ssh)
        .args(["hub", "handoff", &cfg.me])
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .context("asking the hub over ssh")?;
    if !out.status.success() {
        bail!("the hub would not hand over this machine's secrets");
    }
    serde_json::from_slice(&out.stdout).context("parsing the hub's answer")
}

/// Write `content` to a root-only file through sudo.
fn sudo_write(path: &str, content: &str) -> Result<()> {
    let mut child = Command::new("sudo")
        .args([
            "sh",
            "-c",
            r#"umask 077 && mkdir -p "$(dirname "$1")" && cat > "$1.new" && mv -f "$1.new" "$1""#,
            "sh",
            path,
        ])
        .stdin(Stdio::piped())
        .spawn()
        .context("running sudo")?;
    child.stdin.take().unwrap().write_all(content.as_bytes())?;
    if !child.wait()?.success() {
        bail!("writing {path} failed");
    }
    eprintln!("  {path}");
    Ok(())
}

fn write_private(path: &Path, content: &str) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("hub-new");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(content.as_bytes())?;
    std::fs::rename(&tmp, path)?;
    eprintln!("  {}", path.display());
    Ok(())
}

pub fn join(cfg: &Config) -> Result<()> {
    if util::is_root() {
        bail!("run it as yourself, not with sudo: it asks for sudo when it needs it");
    }
    let files = fetch(cfg)?;
    if files.is_empty() {
        bail!(
            "the hub has nothing for {} in ~/hub-handoff: run the hub's setup first",
            cfg.me
        );
    }
    eprintln!(
        "hub: joining {} ({} secrets from the hub)",
        cfg.me,
        files.len()
    );

    // The shared build: sccache's client config.
    if let (Some(tok), Some(url)) = (
        files.get("sccache-client.token"),
        cfg.services.build_scheduler.as_deref(),
    ) {
        let conf = format!(
            "# Written by `hub join`: builds go to the sccache-dist scheduler on the hub.\n\
             [dist]\nscheduler_url = \"{url}\"\ntoolchains = []\n\
             toolchain_cache_size = 10737418240\n\n[dist.auth]\ntype = \"token\"\ntoken = \"{tok}\"\n"
        );
        write_private(&util::home().join(".config/sccache/config"), &conf)?;
        let _ = Command::new("sccache").arg("--stop-server").output();
    }

    // Shared shell history: log atuin in with the account the hub made.
    if let (Some(user), Some(pass), Some(key)) = (
        files.get("atuin.user"),
        files.get("atuin.password"),
        files.get("atuin.key"),
    ) {
        let session = util::home().join(".local/share/atuin/session");
        if session.exists() {
            eprintln!("  atuin: already logged in");
        } else {
            util::run(
                Command::new("atuin")
                    .args([
                        "login",
                        "--username",
                        user,
                        "--password",
                        pass,
                        "--key",
                        key,
                    ])
                    .stdout(Stdio::null()),
            )
            .context("atuin login")?;
            eprintln!("  atuin: logged in as {user}");
        }
        let _ = Command::new("atuin")
            .arg("sync")
            .stdout(Stdio::null())
            .status();
    }

    // The container registry (scripts/publish-image.sh in nixos-config).
    if let (Some(tok), Some(user), Some(registry)) = (
        files.get("registry.token"),
        files.get("registry.user"),
        cfg.services.registry.as_deref(),
    ) {
        let login = || -> Result<()> {
            let authfile = util::home().join(".config/containers/auth.json");
            std::fs::create_dir_all(authfile.parent().unwrap())?;
            let mut child = Command::new("podman")
                .arg("login")
                .arg("--authfile")
                .arg(&authfile)
                .args([
                    "--tls-verify=false",
                    "--username",
                    user,
                    "--password-stdin",
                    registry,
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .context("running podman login (is podman installed?)")?;
            child.stdin.take().unwrap().write_all(tok.as_bytes())?;
            if !child.wait()?.success() {
                bail!("podman login {registry} failed");
            }
            Ok(())
        };
        match login() {
            Ok(()) => eprintln!("  podman: logged in to {registry}"),
            Err(e) => eprintln!("  podman: {e:#} (skipped)"),
        }
    }

    // Root-only: the cache and build-server tokens, the builder key.
    let mut restart = Vec::new();
    if cfg.host.cache_client
        && let Some(tok) = files.get("attic.token")
    {
        let cache = cfg
            .services
            .cache
            .as_deref()
            .context("no cache host in $HUB_CONFIG")?;
        sudo_write("/var/lib/secrets/attic-push.token", tok)?;
        sudo_write(
            "/var/lib/secrets/attic-netrc",
            &format!("machine {cache}\npassword {tok}\n"),
        )?;
        restart.push("attic-upload.service");
    }
    if cfg.host.build_server
        && let Some(tok) = files.get("sccache-server.token")
    {
        sudo_write("/var/lib/secrets/sccache-dist-server.token", tok)?;
        restart.push("sccache-dist-server.service");
    }
    if cfg.host.nix_builder
        && let Some(key) = files.get("hub-builder.key")
    {
        // ssh wants the key to end with a newline.
        sudo_write("/var/lib/secrets/hub-builder.key", &format!("{key}\n"))?;
    }
    if !restart.is_empty() {
        util::run(
            Command::new("sudo")
                .args(["systemctl", "restart"])
                .args(&restart),
        )?;
    }
    eprintln!("hub: {} joined", cfg.me);
    Ok(())
}
