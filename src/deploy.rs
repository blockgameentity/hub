//! `hub deploy [NODE]`: put the pushed commit of nixos-config on a machine.
//!
//! From anywhere: the commit must be committed and on origin (`--push` pushes
//! it). The target builds it as its own user (from its /etc/nixos clone, moved
//! forward to the commit, or else straight from GitHub), then asks for sudo
//! once and switches inside a transient systemd unit, so a dropped SSH session
//! cannot leave it half done. After the switch the unit checks that the
//! machine is still on the tailnet (a `tailscale ping` of the machine the
//! deploy came from, for up to 90 s); if it is not, it switches back to the
//! generation it came from. The result goes to ntfy.

use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use crate::config::Config;
use crate::util::{self, output, shell_quote};
use crate::{fleet, nodes};

const PROFILE: &str = "/nix/var/nix/profiles/system";
const RESULTS: &str = "/run/hub-deploy";
const DEFAULT_FLAKE: &str = "github:blockgameentity/nixos-config";
const DEFAULT_DIR: &str = "/etc/nixos";

fn flake_dir(cfg: &Config) -> &str {
    cfg.services.flake_dir.as_deref().unwrap_or(DEFAULT_DIR)
}

fn git(dir: &str) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir);
    c
}

/// The commit to deploy: HEAD of the local clone, clean and on origin.
fn pushed_head(dir: &str, push: bool) -> Result<String> {
    let dirty = output(git(dir).args(["status", "--porcelain", "--untracked-files=no"]))?;
    if !dirty.is_empty() {
        bail!("{dir} has uncommitted changes: commit them first\n{dirty}");
    }
    let head = output(git(dir).args(["rev-parse", "HEAD"]))?;
    util::run(git(dir).args(["fetch", "--quiet", "origin"]))?;
    let on_origin = git(dir)
        .args(["branch", "--remotes", "--contains", &head])
        .output()
        .is_ok_and(|o| !o.stdout.trim_ascii().is_empty());
    if !on_origin {
        if !push {
            bail!(
                "{} is not on origin yet: push it, or run with --push",
                &head[..12]
            );
        }
        let branch = output(git(dir).args(["rev-parse", "--abbrev-ref", "HEAD"]))?;
        if branch == "HEAD" {
            bail!("detached HEAD: check out a branch to push");
        }
        util::run(git(dir).args(["push", "origin", &branch]))?;
    }
    Ok(head)
}

/// `hub deploy NODE` on the machine you are at.
pub fn deploy(cfg: &Config, node: Option<&str>, push: bool, boot: bool) -> Result<ExitCode> {
    let name = node.unwrap_or(&cfg.me).to_owned();
    let target = cfg.node(&name)?;
    let rev = pushed_head(flake_dir(cfg), push)?;
    let short = rev[..12].to_owned();
    // Whom the target pings after switching: us, or the hub if we are not a node.
    let ping = cfg
        .me_node()
        .filter(|_| name != cfg.me)
        .map(|n| nodes::host(n).to_owned())
        .or_else(|| (name != cfg.hub).then(|| nodes::host(cfg.hub_node()).to_owned()));
    eprintln!("hub: deploying {short} to {name}");
    let mut args = vec![
        "deploy-target".to_owned(),
        "--rev".into(),
        rev.clone(),
        "--host".into(),
        name.clone(),
    ];
    if boot {
        args.push("--boot".into());
    }
    if let Some(p) = &ping {
        args.extend(["--ping".into(), p.clone()]);
    }
    let started = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let code = if name == cfg.me {
        let st = Command::new(std::env::current_exe()?)
            .args(&args)
            .status()
            .context("running the deploy")?;
        crate::exit_code(st)
    } else {
        if target.sleeps {
            fleet::wake(cfg, &name, 300)?;
        }
        let quoted: Vec<String> = args.iter().map(|a| shell_quote(a)).collect();
        let code = crate::forward(&target.ssh, "hub", &quoted, true)?;
        if code == ExitCode::SUCCESS {
            code
        } else {
            // A switch that restarts tailscaled drops this SSH session while
            // the unit carries on: ask again for the real outcome.
            eprintln!("hub: the session ended early; asking {name} how the deploy went");
            std::thread::sleep(Duration::from_secs(10));
            crate::forward(
                &target.ssh,
                "hub",
                &[
                    "deploy-status".into(),
                    "--since".into(),
                    started.to_string(),
                ],
                false,
            )
            .unwrap_or(code)
        }
    };
    let ok = code == ExitCode::SUCCESS;
    let _ = fleet::notify(
        cfg,
        "hub",
        &format!("deploy {name}: {}", if ok { "done" } else { "FAILED" }),
        &format!(
            "{short} on {name}{}",
            if boot { " (next boot)" } else { "" }
        ),
        if ok { 2 } else { 4 },
        &[if ok { "white_check_mark" } else { "x" }],
    );
    Ok(code)
}

/// On the target: build `rev`, then switch to it as root.
pub fn target(
    cfg: &Config,
    rev: &str,
    host: &str,
    boot: bool,
    ping: Option<&str>,
) -> Result<ExitCode> {
    if rev.len() != 40 || !rev.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("not a commit: {rev}");
    }
    let dir = flake_dir(cfg);
    let flake = if Path::new(dir).join(".git").exists() {
        let head = output(git(dir).args(["rev-parse", "HEAD"]))?;
        if head != rev {
            let dirty = output(git(dir).args(["status", "--porcelain", "--untracked-files=no"]))?;
            if !dirty.is_empty() {
                bail!("{dir} on {host} has local changes; leaving it alone\n{dirty}");
            }
            util::run(git(dir).args(["fetch", "--quiet", "origin"]))?;
            util::run(git(dir).args(["merge", "--quiet", "--ff-only", rev]))
                .with_context(|| format!("{dir} on {host} cannot move forward to {rev}"))?;
        }
        dir.to_owned()
    } else {
        let base = cfg.services.flake.as_deref().unwrap_or(DEFAULT_FLAKE);
        format!("{base}/{rev}")
    };
    eprintln!("hub: building {host} from {flake}");
    let sys = output(
        Command::new("nix")
            .args(["build", "--no-link", "--print-out-paths"])
            .arg(format!(
                "{flake}#nixosConfigurations.{host}.config.system.build.toplevel"
            ))
            .stdin(Stdio::null()),
    )?;
    if !sys.starts_with("/nix/store/") || sys.contains(char::is_whitespace) {
        bail!("unexpected build result {sys:?}");
    }
    let current = std::fs::read_link("/run/current-system").unwrap_or_default();
    if !boot && current == Path::new(&sys) {
        eprintln!("hub: {host} already runs {}", &rev[..12]);
        return Ok(ExitCode::SUCCESS);
    }
    let mut activate = vec!["deploy-activate".to_owned(), "--system".into(), sys.clone()];
    if boot {
        activate.push("--boot".into());
    }
    if let Some(p) = ping {
        activate.extend(["--ping".into(), p.to_owned()]);
    }
    run_as_root_unit(&activate)
}

/// `hub deploy NODE --rollback`: back to the generation before the current one.
pub fn rollback(cfg: &Config, node: Option<&str>) -> Result<ExitCode> {
    let name = node.unwrap_or(&cfg.me);
    let target = cfg.node(name)?;
    if name == cfg.me {
        let prev = previous_generation()?;
        eprintln!("hub: rolling {name} back to {}", prev.display());
        return run_as_root_unit(&[
            "deploy-activate".into(),
            "--system".into(),
            prev.to_string_lossy().into_owned(),
        ]);
    }
    if target.sleeps {
        fleet::wake(cfg, name, 300)?;
    }
    crate::forward(
        &target.ssh,
        "hub",
        &["deploy".into(), "--rollback".into()],
        true,
    )
}

fn previous_generation() -> Result<std::path::PathBuf> {
    let cur = std::fs::read_link(PROFILE).context("reading the system profile")?;
    let gen_of = |s: &str| -> Option<u64> {
        s.strip_prefix("system-")?
            .strip_suffix("-link")?
            .parse()
            .ok()
    };
    let cur_n = gen_of(&cur.to_string_lossy()).context("the system profile is not a generation")?;
    let mut best = None;
    for e in std::fs::read_dir("/nix/var/nix/profiles")? {
        let name = e?.file_name().to_string_lossy().into_owned();
        if let Some(n) = gen_of(&name)
            && n < cur_n
            && best.is_none_or(|b| n > b)
        {
            best = Some(n);
        }
    }
    let n = best.context("there is no earlier generation")?;
    std::fs::canonicalize(format!("/nix/var/nix/profiles/system-{n}-link"))
        .context("resolving the earlier generation")
}

/// Ask for sudo once, run `hub ARGS` in a transient unit and follow it.
fn run_as_root_unit(args: &[String]) -> Result<ExitCode> {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let unit = format!("hub-deploy-{stamp}");
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new("sudo");
    cmd.args(["systemd-run", "--quiet", "--collect", "--no-block"])
        .arg(format!("--unit={unit}"))
        .args([
            "--service-type=oneshot",
            "--property=TimeoutStartSec=45min",
            "--setenv=PATH=/run/wrappers/bin:/run/current-system/sw/bin",
        ])
        .arg(format!("--setenv=HUB_DEPLOY_RESULT={RESULTS}/{unit}"))
        .arg("--")
        .arg(&exe)
        .args(args);
    util::run(&mut cmd)?;
    // Follow its output until the result file appears.
    let mut follow = Command::new("journalctl")
        .args(["--follow", "--output=cat", "--lines=all"])
        .arg(format!("--unit={unit}"))
        .spawn()
        .context("following the deploy's log")?;
    let result = format!("{RESULTS}/{unit}");
    let start = Instant::now();
    let outcome = loop {
        std::thread::sleep(Duration::from_secs(1));
        if let Ok(s) = std::fs::read_to_string(&result) {
            break s.trim().to_owned();
        }
        let active = Command::new("systemctl")
            .args(["is-active", "--quiet"])
            .arg(format!("{unit}.service"))
            .status()
            .is_ok_and(|s| s.success());
        if !active && start.elapsed() > Duration::from_secs(5) {
            // Finished (or died) without a result: one more look, then give up.
            std::thread::sleep(Duration::from_secs(1));
            break std::fs::read_to_string(&result)
                .map(|s| s.trim().to_owned())
                .unwrap_or_else(|_| "failed: the deploy unit ended without a result".into());
        }
    };
    std::thread::sleep(Duration::from_millis(500));
    let _ = follow.kill();
    let _ = follow.wait();
    eprintln!("hub: {outcome}");
    Ok(if outcome.starts_with("ok") {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The outcome of the newest deploy unit started at or after `since` (epoch
/// seconds), waiting up to three minutes for it to finish.
pub fn status(since: u64) -> Result<ExitCode> {
    let start = Instant::now();
    let mut seen_unit = false;
    while start.elapsed() < Duration::from_secs(180) {
        let newest = std::fs::read_dir(RESULTS)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                let t: u64 = n.strip_prefix("hub-deploy-")?.parse().ok()?;
                (t >= since).then_some((t, e.path()))
            })
            .max();
        if let Some((_, path)) = newest {
            let s = std::fs::read_to_string(path)?;
            let s = s.trim();
            println!("hub: {s}");
            return Ok(if s.starts_with("ok") {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
        // Still running?
        let running = Command::new("systemctl")
            .args(["list-units", "--no-legend", "--plain", "hub-deploy-*"])
            .output()
            .is_ok_and(|o| !o.stdout.trim_ascii().is_empty());
        seen_unit |= running;
        if !running && (seen_unit || start.elapsed() > Duration::from_secs(20)) {
            break;
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    println!("hub: no deploy result since then (it did not get as far as switching)");
    Ok(ExitCode::FAILURE)
}

/// As root, in the transient unit: switch, check the tailnet, roll back if
/// it is gone. Writes the outcome to $HUB_DEPLOY_RESULT.
pub fn activate(system: &str, boot: bool, ping: Option<&str>) -> Result<ExitCode> {
    let result_file = std::env::var("HUB_DEPLOY_RESULT").ok();
    let outcome = activate_inner(system, boot, ping).unwrap_or_else(|e| format!("failed: {e:#}"));
    eprintln!("{outcome}");
    if let Some(f) = result_file {
        let _ = std::fs::create_dir_all(RESULTS);
        std::fs::write(&f, format!("{outcome}\n"))?;
    }
    Ok(if outcome.starts_with("ok") {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn switch(system: &str, action: &str) -> Result<bool> {
    util::run(Command::new("nix-env").args(["--profile", PROFILE, "--set", system]))?;
    let st = Command::new(format!("{system}/bin/switch-to-configuration"))
        .arg(action)
        .status()
        .context("running switch-to-configuration")?;
    Ok(st.success())
}

fn on_tailnet(peer: &str) -> bool {
    Command::new("tailscale")
        .args(["ping", "--c", "1", "--timeout", "5s", peer])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn activate_inner(system: &str, boot: bool, ping: Option<&str>) -> Result<String> {
    if !system.starts_with("/nix/store/")
        || !Path::new(system)
            .join("bin/switch-to-configuration")
            .exists()
    {
        bail!("{system} is not a NixOS system");
    }
    let old = std::fs::canonicalize("/run/current-system")?;
    if boot {
        return Ok(if switch(system, "boot")? {
            "ok: active from the next boot".into()
        } else {
            "failed: installing the boot entry".into()
        });
    }
    let switched = switch(system, "switch")?;
    if let Some(peer) = ping {
        let start = Instant::now();
        let mut reached = on_tailnet(peer);
        while !reached && start.elapsed() < Duration::from_secs(90) {
            std::thread::sleep(Duration::from_secs(5));
            reached = on_tailnet(peer);
        }
        if !reached {
            eprintln!("cannot reach {peer} over the tailnet after the switch: rolling back");
            let back = switch(&old.to_string_lossy(), "switch")?;
            return Ok(format!(
                "failed: lost the tailnet; rolled back to {}{}",
                old.display(),
                if back { "" } else { " (with errors)" }
            ));
        }
    }
    Ok(if switched {
        "ok: switched".into()
    } else {
        "failed: switched, but some units failed to start (systemctl --failed)".into()
    })
}
