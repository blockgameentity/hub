//! Where a job's cargo runs: on the host (in the repo's flake dev shell when
//! it has one) or in the profile's container, next to the throwaway service
//! containers the profile asks for. Everything started here is removed when
//! the Runner is dropped; a job killed outright leaves containers behind, and
//! the next job removes those (label `mutq.pid` of a process that is gone).

use std::collections::BTreeMap;
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::profile::{Container, Profile};

/// Where a job lives: its name (for container names) and directories.
#[derive(Clone, Copy)]
pub struct Paths<'a> {
    pub job: &'a str,
    pub work: &'a Path,
    pub krate: &'a Path,
    pub root: &'a Path,
}

pub struct Runner {
    kind: Kind,
    /// The profile's env, service ports filled in (host mode sets it on each
    /// command; container mode bakes it into the container).
    env: Vec<(String, String)>,
    started: Vec<String>,
}

enum Kind {
    Host { shell: Vec<String> },
    Container { name: String, shims: PathBuf },
}

impl Runner {
    pub fn start(
        profile: &Profile,
        at: &Paths<'_>,
        token: &str,
        host_shell: Vec<String>,
        mut env: Vec<(String, String)>,
    ) -> Result<Runner> {
        let Paths {
            job,
            work,
            krate,
            root,
        } = *at;
        reap_stale();
        let mut r = Runner {
            kind: Kind::Host { shell: host_shell },
            env: Vec::new(),
            started: Vec::new(),
        };

        let mut ports = BTreeMap::new();
        for (svc, s) in &profile.services {
            let name = format!("mutq-{job}-{svc}");
            let port = free_port()?;
            println!("starting service {svc} ({}) on 127.0.0.1:{port}", s.image);
            let mut c = podman();
            c.args(["run", "-d", "--name", &name, "--label", &pid_label()])
                .args(["-p", &format!("127.0.0.1:{port}:{}", s.port)]);
            for (k, v) in &s.env {
                c.args(["-e", &format!("{k}={v}")]);
            }
            c.arg(&s.image).stdout(Stdio::null());
            check(&mut c)?;
            r.started.push(name.clone());
            ports.insert(svc.clone(), port);
            if let Err(e) = wait_ready(&name, port, &s.ready, s.ready_user.as_deref()) {
                bail!("service {svc}: {e}\n{}", diagnose(&name));
            }
        }
        for (k, v) in &profile.env {
            let mut v = v.clone();
            for (svc, port) in &ports {
                v = v.replace(&format!("{{{svc}}}"), &port.to_string());
            }
            env.push((k.clone(), v));
        }

        if let Some(c) = &profile.container {
            let name = format!("mutq-{job}");
            let image = image(c, root)?;
            let cache = root.join("cargo");
            fs::create_dir_all(cache.join("registry"))?;
            fs::create_dir_all(cache.join("git"))?;
            let w = path_str(work)?;
            let mut run = podman();
            run.args(["run", "-d", "--name", &name, "--label", &pid_label()])
                .args(["--network", "host", "-v", &format!("{w}:{w}")])
                .args([
                    "-v",
                    &format!(
                        "{}:{}/registry",
                        path_str(&cache.join("registry"))?,
                        c.cargo_home
                    ),
                ])
                .args([
                    "-v",
                    &format!("{}:{}/git", path_str(&cache.join("git"))?, c.cargo_home),
                ]);
            for (k, v) in &env {
                run.args(["-e", &format!("{k}={v}")]);
            }
            run.args(["--entrypoint", "sleep", &image, "infinity"])
                .stdout(Stdio::null());
            check(&mut run)?;
            r.started.push(name.clone());

            // Fetch once with the server's GitHub token (private git
            // dependencies), so the token never sits in the container
            // environment; every later cargo runs offline.
            println!("cargo fetch (in {image})");
            let mut f = podman();
            f.args(["exec", "-w", path_str(krate)?])
                .args([
                    "-e",
                    "CARGO_NET_GIT_FETCH_WITH_CLI=true",
                    "-e",
                    "GIT_CONFIG_COUNT=1",
                ])
                .args([
                    "-e",
                    &format!(
                        "GIT_CONFIG_KEY_0=url.https://x-access-token:{token}@github.com/.insteadOf"
                    ),
                ])
                .args(["-e", "GIT_CONFIG_VALUE_0=https://github.com/", &name])
                .args(["cargo", "fetch", "--quiet"]);
            check(&mut f).context("cargo fetch")?;

            // Claude runs on the host; its `cargo` is this shim into the
            // container. Outside the work tree, where Claude cannot edit it.
            let shims = root.join("shims").join(job);
            fs::create_dir_all(&shims)?;
            let shim = shims.join("cargo");
            fs::write(
                &shim,
                format!(
                    "#!/bin/sh\n\
                     export XDG_RUNTIME_DIR=\"${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}\"\n\
                     exec podman exec -i -w \"$PWD\" -e CARGO_NET_OFFLINE=true {name} cargo \"$@\"\n"
                ),
            )?;
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&shim, fs::Permissions::from_mode(0o755))?;
            r.kind = Kind::Container { name, shims };
        } else {
            r.env = env;
        }
        Ok(r)
    }

    pub fn in_container(&self) -> bool {
        matches!(self.kind, Kind::Container { .. })
    }

    /// `cargo ARGS` in `cwd`, wherever cargo runs for this job.
    pub fn cargo(&self, cwd: &Path, args: &[&str]) -> Command {
        match &self.kind {
            Kind::Container { name, .. } => {
                let mut c = podman();
                c.args(["exec", "-i", "-w"])
                    .arg(cwd)
                    .args(["-e", "CARGO_NET_OFFLINE=true", name, "cargo"])
                    .args(args);
                c
            }
            Kind::Host { .. } => {
                let mut argv = vec!["cargo"];
                argv.extend(args);
                self.host(cwd, &argv)
            }
        }
    }

    /// A host program (Claude) that itself runs cargo: in the dev shell, or
    /// with the container shim first on PATH.
    pub fn host(&self, cwd: &Path, argv: &[&str]) -> Command {
        let mut c;
        match &self.kind {
            Kind::Host { shell } => {
                let mut all: Vec<&str> = shell.iter().map(String::as_str).collect();
                all.extend(argv);
                c = Command::new(all[0]);
                c.args(&all[1..]);
            }
            Kind::Container { shims, .. } => {
                c = Command::new(argv[0]);
                c.args(&argv[1..]);
                let path = std::env::var_os("PATH").unwrap_or_default();
                let mut dirs = vec![shims.clone()];
                dirs.extend(std::env::split_paths(&path));
                c.env("PATH", std::env::join_paths(dirs).unwrap_or(path));
            }
        }
        c.current_dir(cwd)
            .env("CARGO_TERM_COLOR", "never")
            .envs(self.env.iter().cloned());
        c
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        for name in self.started.iter().rev() {
            let _ = podman()
                .args(["rm", "-f", "-t", "5", name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if let Kind::Container { shims, .. } = &self.kind {
            let _ = fs::remove_dir_all(shims);
        }
    }
}

/// The profile's image, built from its Containerfile when missing.
fn image(c: &Container, root: &Path) -> Result<String> {
    let Some(file) = &c.containerfile else {
        return Ok(c.image.clone());
    };
    // /nix/store/<hash>-name: the hash changes whenever the file does.
    let base = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let tag: String = base.chars().take_while(|ch| *ch != '-').take(12).collect();
    let tag = if tag.is_empty() {
        "latest".to_owned()
    } else {
        tag
    };
    let image = format!("{}:{tag}", c.image);
    let exists = podman()
        .args(["image", "exists", &image])
        .status()
        .context("running podman")?
        .success();
    if !exists {
        println!("building {image} from {}", file.display());
        // An empty context: the Containerfiles copy nothing in.
        let ctx = root.join("build-context");
        fs::create_dir_all(&ctx)?;
        check(
            podman()
                .args(["build", "-q", "-t", &image, "-f"])
                .arg(file)
                .arg(&ctx),
        )?;
    }
    Ok(image)
}

fn wait_ready(name: &str, port: u16, ready: &[String], user: Option<&str>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(120);
    let addr = ([127, 0, 0, 1], port).into();
    loop {
        let ok = if ready.is_empty() {
            TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok()
        } else {
            let mut c = podman();
            c.arg("exec");
            if let Some(u) = user {
                c.args(["--user", u]);
            }
            c.arg(name)
                .args(ready)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        if ok {
            return Ok(());
        }
        if !running(name) {
            bail!("the container stopped");
        }
        if Instant::now() > deadline {
            bail!("not ready after 2 minutes");
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn running(name: &str) -> bool {
    podman()
        .args(["inspect", "-f", "{{.State.Running}}", name])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "true")
}

/// A failed service's state and last log lines, for the job log.
fn diagnose(name: &str) -> String {
    let out = |args: &[&str]| {
        podman()
            .args(args)
            .output()
            .map(|o| {
                let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
                s.push_str(&String::from_utf8_lossy(&o.stderr));
                s
            })
            .unwrap_or_default()
    };
    let state = out(&[
        "inspect",
        "-f",
        "status={{.State.Status}} exit={{.State.ExitCode}} oom={{.State.OOMKilled}}",
        name,
    ]);
    let logs = out(&["logs", "--tail", "20", name]);
    format!("{}\n{}", state.trim(), logs.trim_end())
}

/// Remove containers of mutq jobs whose process is gone (killed jobs).
fn reap_stale() {
    let Ok(out) = podman()
        .args(["ps", "-a", "--filter", "label=mutq.pid"])
        .args(["--format", "{{.Names}} {{index .Labels \"mutq.pid\"}}"])
        .output()
    else {
        return;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((name, pid)) = line.split_once(' ') else {
            continue;
        };
        if !Path::new("/proc").join(pid.trim()).exists() {
            println!("removing leftover container {name}");
            let _ = podman()
                .args(["rm", "-f", name])
                .stdout(Stdio::null())
                .status();
        }
    }
}

fn pid_label() -> String {
    format!("mutq.pid={}", std::process::id())
}

/// Rootless podman needs XDG_RUNTIME_DIR, which Tailscale SSH sessions (and
/// so the queue's jobs) do not have.
fn podman() -> Command {
    let mut c = Command::new("podman");
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = fs::metadata("/proc/self") {
            c.env("XDG_RUNTIME_DIR", format!("/run/user/{}", meta.uid()));
        }
    }
    c
}

fn free_port() -> Result<u16> {
    Ok(TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port())
}

fn path_str(p: &Path) -> Result<&str> {
    p.to_str().context("non-UTF-8 path")
}

fn check(c: &mut Command) -> Result<()> {
    let status = c
        .status()
        .with_context(|| format!("running {:?}", c.get_program()))?;
    if !status.success() {
        bail!(
            "{:?} {:?} failed: {status}",
            c.get_program(),
            c.get_args().take(3).collect::<Vec<_>>()
        );
    }
    Ok(())
}
