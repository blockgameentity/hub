//! `hub queue` (also installed as `mutq`): queue cargo-mutants passes, let
//! Claude Code fix the tests from the results, and open a pull request. See
//! docs/mutq.md in nixos-config.
//!
//! The queue lives on the hub (pueue there), one group per node that runs
//! jobs. New jobs go into the hub's group; `balance`, from a timer, hands
//! queued ones to idle nodes, waking them first. A job in another node's group
//! runs there over Tailscale SSH, its output streaming back into pueue.

use std::process::{Command, ExitCode};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};

use crate::config::Config;
use crate::{forward, job, nodes, pueue};

/// How long a job waits for a sleeping node to come up.
const WAKE_TIMEOUT: Duration = Duration::from_secs(300);
/// Exit code of a job its node never answered for (it is queued again on the hub).
const EX_TEMPFAIL: u8 = 75;

/// What to test. Every value is validated: the command line travels through
/// the server's login shell and pueue's `sh -c`.
#[derive(Args, Clone, Debug, PartialEq)]
pub struct Target {
    /// OWNER/REPO or any github.com URL of it.
    #[arg(value_parser = parse_repo)]
    repo: String,
    /// Branch to test and open the PR against (default: the repo's default branch).
    #[arg(long, value_parser = parse_path)]
    base: Option<String>,
    /// Only these packages (`cargo mutants -p`); repeat for several.
    #[arg(short = 'p', long = "package", value_parser = parse_package)]
    packages: Vec<String>,
    /// Workspace directory inside the repo (default: the repo's profile, or the root).
    #[arg(long, value_parser = parse_path)]
    dir: Option<String>,
    /// Stop after the second cargo-mutants pass: no commit, no push, no pull
    /// request; the work tree is kept for a look.
    #[arg(long)]
    no_pr: bool,
}

impl Target {
    fn to_args(&self) -> Vec<String> {
        let mut v = vec![self.repo.clone()];
        if let Some(b) = &self.base {
            v.extend(["--base".into(), b.clone()]);
        }
        for p in &self.packages {
            v.extend(["-p".into(), p.clone()]);
        }
        if let Some(d) = &self.dir {
            v.extend(["--dir".into(), d.clone()]);
        }
        if self.no_pr {
            v.push("--no-pr".into());
        }
        v
    }
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Queue a repository.
    Add {
        #[command(flatten)]
        target: Target,
        /// Split the mutants into N jobs (cargo-mutants shards), each with its
        /// own pull request. For workspaces too big for one sitting.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=64))]
        shards: u32,
        /// Run it on this node and nowhere else (default: the hub's queue,
        /// from which idle nodes take work).
        #[arg(long, value_parser = parse_node)]
        on: Option<String>,
    },
    /// Show queued, running and finished jobs, per node.
    #[command(alias = "ls")]
    Status,
    /// Hand queued jobs to idle nodes, waking them (the hub runs this from a timer).
    Balance,
    /// Print a job's output.
    Log { id: u32 },
    /// Stream a running job's output.
    Follow { id: u32 },
    /// Stop a running job, or drop a queued one.
    Cancel { id: u32 },
    /// Run one job in the foreground (what the queue executes).
    Run {
        #[command(flatten)]
        target: Target,
        /// Only shard K of N (0-based), as `cargo mutants --shard K/N`.
        #[arg(long, value_parser = parse_shard)]
        shard: Option<(u32, u32)>,
    },
}

impl Cmd {
    /// The command line again, from validated values only.
    fn to_args(&self) -> Vec<String> {
        match self {
            Cmd::Add { target, shards, on } => {
                let mut v = vec!["add".to_owned()];
                v.extend(target.to_args());
                if *shards > 1 {
                    v.extend(["--shards".into(), shards.to_string()]);
                }
                if let Some(n) = on {
                    v.extend(["--on".into(), n.clone()]);
                }
                v
            }
            Cmd::Run { target, shard } => {
                let mut v = vec!["run".to_owned()];
                v.extend(target.to_args());
                if let Some((k, n)) = shard {
                    v.extend(["--shard".into(), format!("{k}/{n}")]);
                }
                v
            }
            Cmd::Status => vec!["status".into()],
            Cmd::Balance => vec!["balance".into()],
            Cmd::Log { id } => vec!["log".into(), id.to_string()],
            Cmd::Follow { id } => vec!["follow".into(), id.to_string()],
            Cmd::Cancel { id } => vec!["cancel".into(), id.to_string()],
        }
    }
}

pub fn dispatch(cfg: &Config, cmd: &Cmd) -> Result<ExitCode> {
    if let Cmd::Run { target, shard } = cmd {
        if cfg.is_hub()
            && let Some(node) = std::env::var("PUEUE_GROUP")
                .ok()
                .and_then(|g| cfg.node_for_group(&g).map(str::to_owned))
                .filter(|n| *n != cfg.hub)
        {
            return run_on(cfg, &node, cmd);
        }
        if cfg.is_hub() || cfg.runs_jobs() {
            let scope = job::Scope {
                packages: target.packages.clone(),
                shard: *shard,
                dir: target.dir.clone(),
                no_pr: target.no_pr,
            };
            return job::run(&target.repo, target.base.as_deref(), scope)
                .map(|()| ExitCode::SUCCESS);
        }
    }
    if !cfg.is_hub() {
        // A terminal only where something streams (follow) or runs for hours
        // (run), so Ctrl-C reaches the far side.
        let tty = matches!(cmd, Cmd::Follow { .. } | Cmd::Run { .. });
        return forward(&cfg.hub_node().ssh, "mutq", &cmd.to_args(), tty);
    }
    match cmd {
        Cmd::Add { target, shards, on } => add(cfg, target, *shards, on.as_deref()),
        Cmd::Run { .. } => unreachable!(),
        Cmd::Status => status(cfg),
        Cmd::Balance => balance(cfg),
        Cmd::Log { id } => pueue::run(&["log", &id.to_string()]),
        Cmd::Follow { id } => pueue::run(&["follow", &id.to_string()]),
        Cmd::Cancel { id } => {
            let id = id.to_string();
            // kill only applies to a running job; remove clears it either way.
            let _ = Command::new("pueue")
                .args(["kill", &id])
                .stderr(std::process::Stdio::null())
                .status();
            pueue::run(&["remove", &id])
        }
    }
}

fn label_of(target: &Target, shard: Option<(u32, u32)>, on: Option<&str>) -> String {
    let mut label = target.repo.clone();
    if !target.packages.is_empty() {
        label.push_str(&format!(" {}", target.packages.join(",")));
    }
    if let Some((k, n)) = shard {
        label.push_str(&format!(" {k}/{n}"));
    }
    if let Some(node) = on {
        label.push_str(&format!(" @{node}"));
    }
    label
}

fn add(cfg: &Config, target: &Target, shards: u32, on: Option<&str>) -> Result<ExitCode> {
    let node = on.unwrap_or(&cfg.hub);
    let slot = cfg
        .node(node)?
        .queue
        .as_ref()
        .with_context(|| format!("{node} does not run queue jobs"))?;
    // Fail now, not hours later in the queue, if the hub cannot see the repo.
    let out = Command::new("gh")
        .args([
            "repo",
            "view",
            &target.repo,
            "--json",
            "nameWithOwner",
            "-q",
            ".nameWithOwner",
        ])
        .output()
        .context("running gh (is it logged in on the hub? `gh auth login`)")?;
    if !out.status.success() {
        bail!(
            "cannot access {} on GitHub: {}",
            target.repo,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let mut target = target.clone();
    target.repo = String::from_utf8(out.stdout)?.trim().to_owned();

    for (_, q) in cfg.queue_nodes() {
        pueue::ensure_group(&q.group, q.parallel);
    }
    let home = std::env::var("HOME").context("HOME is not set")?;
    let mut ids = Vec::new();
    for k in 0..shards {
        let shard = (shards > 1).then_some((k, shards));
        let task = Cmd::Run {
            target: target.clone(),
            shard,
        };
        let label = label_of(&target, shard, on);
        let mut command = vec!["mutq".to_owned()];
        command.extend(task.to_args());
        let id = pueue::add(&slot.group, &label, 0, &home, &command, None)?;
        println!("queued #{id}: {label}");
        ids.push(id);
    }
    let id = ids[0];
    println!("  mutq log {id}    mutq follow {id}    mutq status");
    Ok(ExitCode::SUCCESS)
}

fn status(cfg: &Config) -> Result<ExitCode> {
    let tasks = pueue::tasks()?;
    let mut code = ExitCode::SUCCESS;
    for (node, q) in cfg.queue_nodes() {
        let (queued, running) = pueue::load(&tasks, &q.group);
        println!("== {node}: {running} running, {queued} queued");
        if tasks.iter().any(|t| t.group == q.group) {
            code = pueue::run(&["status", "--group", &q.group])?;
        }
    }
    Ok(code)
}

/// One step of work stealing: every node with a free slot and nothing queued
/// takes one queued job from the busiest group. A sleeping node is woken and
/// served on a later run, once it answers, so nothing is handed to a machine
/// that is off.
fn balance(cfg: &Config) -> Result<ExitCode> {
    let mut tasks = pueue::tasks()?;
    for (node, q) in cfg.queue_nodes() {
        let (queued, running) = pueue::load(&tasks, &q.group);
        if queued > 0 || running >= q.parallel as usize {
            continue;
        }
        let donor = cfg
            .queue_nodes()
            .filter(|(n, _)| *n != node)
            .map(|(_, d)| (d, pueue::load(&tasks, &d.group)))
            // Only from a group that is itself busy: a free slot there takes
            // its own work.
            .filter(|(d, (dq, dr))| *dq > 0 && *dr >= d.parallel as usize)
            .max_by_key(|(_, (dq, _))| *dq);
        let Some((donor, _)) = donor else { continue };
        // The back of the donor's line: lowest priority, newest.
        let Some(task) = tasks
            .iter()
            .filter(|t| {
                t.group == donor.group && t.status() == pueue::Status::Queued && !t.pinned()
            })
            .min_by_key(|t| (t.priority, std::cmp::Reverse(t.id)))
            .cloned()
        else {
            continue;
        };
        let n = cfg.node(node)?;
        if node != cfg.hub && !nodes::awake(n) {
            if n.sleeps && n.mac.is_some() {
                nodes::send_wake(node, n)?;
                println!("{node}: asleep, woken for #{}", task.id);
            } else {
                println!("{node}: not answering");
            }
            continue;
        }
        pueue::ensure_group(&q.group, q.parallel);
        match pueue::move_to(&task, &q.group) {
            Ok(id) => {
                println!(
                    "{node}: took #{} as #{id}: {}",
                    task.id,
                    task.label.as_deref().unwrap_or("")
                );
                tasks = pueue::tasks()?;
            }
            Err(e) => println!("{node}: {e:#}"),
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// A job pueue started in another node's group: run it there.
fn run_on(cfg: &Config, node: &str, cmd: &Cmd) -> Result<ExitCode> {
    let n = cfg.node(node)?;
    let up = if n.sleeps && n.mac.is_some() {
        nodes::wake_and_wait(node, n, WAKE_TIMEOUT)?
    } else {
        nodes::awake(n)
    };
    if !up {
        // Back into the hub's own group, where it runs here instead.
        let line = format!("mutq {}", shell_join(&cmd.to_args()));
        let me = pueue::tasks()?
            .into_iter()
            .find(|t| t.status() == pueue::Status::Running && t.command == line);
        let hub_group = &cfg.hub_node().queue.as_ref().expect("checked").group;
        let id = match me {
            Some(t) => {
                let mut copy = t.clone();
                copy.label = copy.label.map(|l| l.replace(&format!(" @{node}"), ""));
                pueue::add(
                    hub_group,
                    copy.label.as_deref().unwrap_or(&line),
                    copy.priority,
                    &copy.path,
                    std::slice::from_ref(&copy.command),
                    Some(&copy.envs),
                )?
            }
            None => {
                let home = std::env::var("HOME").context("HOME is not set")?;
                pueue::add(
                    hub_group,
                    &line,
                    0,
                    &home,
                    std::slice::from_ref(&line),
                    None,
                )?
            }
        };
        eprintln!(
            "hub: {node} did not answer; queued again on {} as #{id}",
            cfg.hub
        );
        return Ok(ExitCode::from(EX_TEMPFAIL));
    }
    println!("hub: running on {node}");
    let status = Command::new("ssh")
        .args([
            "-tt",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=accept-new",
            "-o",
            "ServerAliveInterval=30",
            "-o",
            "ServerAliveCountMax=10",
            &n.ssh,
            "--",
            "mutq",
        ])
        .args(cmd.to_args())
        .status()
        .context("running ssh")?;
    Ok(crate::exit_code(status))
}

/// Words that are all validated (see Target) need no quoting; joined the way
/// pueue joins `pueue add -- a b c`.
fn shell_join(args: &[String]) -> String {
    args.join(" ")
}

/// A node name as it appears in the config.
fn parse_node(s: &str) -> Result<String, String> {
    let ok = !s.is_empty()
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(s.to_owned())
    } else {
        Err(format!("not a node name: {s:?}"))
    }
}

/// A GitHub repository as OWNER/REPO, from that form or any URL of it.
fn parse_repo(s: &str) -> Result<String, String> {
    let s = s.trim();
    let path = [
        "https://github.com/",
        "http://github.com/",
        "github.com/",
        "git@github.com:",
    ]
    .iter()
    .find_map(|p| s.strip_prefix(p))
    .unwrap_or(s);
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    let (Some(owner), Some(name)) = (parts.next(), parts.next()) else {
        return Err(format!("expected OWNER/REPO, got {s:?}"));
    };
    // Anything after OWNER/REPO in a URL (/tree/main, /pulls) is not part of it.
    let ok = |p: &str| {
        !p.is_empty()
            && p != "."
            && p != ".."
            && !p.starts_with('-')
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    };
    if !ok(owner) || !ok(name) {
        return Err(format!("not a GitHub repository: {s:?}"));
    }
    Ok(format!("{owner}/{name}"))
}

/// A branch name or a relative directory, made only of characters that are
/// safe in a shell word.
fn parse_path(s: &str) -> Result<String, String> {
    let ok = !s.is_empty()
        && !s.starts_with('-')
        && !s.starts_with('/')
        && !s.ends_with('/')
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c));
    if ok {
        Ok(s.to_owned())
    } else {
        Err(format!("unsupported name: {s:?}"))
    }
}

/// A cargo package name.
fn parse_package(s: &str) -> Result<String, String> {
    let ok = !s.is_empty()
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c));
    if ok {
        Ok(s.to_owned())
    } else {
        Err(format!("not a package name: {s:?}"))
    }
}

/// `K/N` with K < N.
fn parse_shard(s: &str) -> Result<(u32, u32), String> {
    let err = || format!("expected K/N with 0 <= K < N, got {s:?}");
    let (k, n) = s.split_once('/').ok_or_else(err)?;
    let (k, n): (u32, u32) = (k.parse().map_err(|_| err())?, n.parse().map_err(|_| err())?);
    if k < n { Ok((k, n)) } else { Err(err()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: Cmd,
    }

    #[test]
    fn repo_forms() {
        for s in [
            "owner/repo",
            "https://github.com/owner/repo",
            "https://github.com/owner/repo.git",
            "https://github.com/owner/repo/",
            "https://github.com/owner/repo/tree/main/src",
            "github.com/owner/repo",
            "git@github.com:owner/repo.git",
            "  owner/repo  ",
        ] {
            assert_eq!(parse_repo(s).as_deref(), Ok("owner/repo"), "{s}");
        }
        assert_eq!(
            parse_repo("My-Org/my_repo.rs").as_deref(),
            Ok("My-Org/my_repo.rs")
        );
    }

    #[test]
    fn repo_rejects() {
        for s in [
            "",
            "repo",
            "owner/",
            "/repo",
            "owner/repo;rm -rf ~",
            "owner/$(id)",
            "../repo",
            "owner/..",
            "-o/repo",
            "https://gitlab.com/owner/repo",
        ] {
            assert!(parse_repo(s).is_err(), "{s}");
        }
    }

    #[test]
    fn paths() {
        for s in ["main", "release/1.2", "feat_x-y.z", "src-tauri"] {
            assert_eq!(parse_path(s).as_deref(), Ok(s));
        }
        for s in [
            "", "-x", "/a", "a/", "a..b", "../x", "a b", "a;b", "$(id)", "a`b`",
        ] {
            assert!(parse_path(s).is_err(), "{s}");
        }
    }

    #[test]
    fn packages() {
        for s in ["ew-api", "ew_db", "x1"] {
            assert_eq!(parse_package(s).as_deref(), Ok(s));
        }
        for s in ["", "-p", "a/b", "a b", "a;b", "a.b"] {
            assert!(parse_package(s).is_err(), "{s}");
        }
    }

    #[test]
    fn shards() {
        assert_eq!(parse_shard("0/6"), Ok((0, 6)));
        assert_eq!(parse_shard("5/6"), Ok((5, 6)));
        for s in ["6/6", "1/0", "x/2", "1", "1/2/3", "-1/2"] {
            assert!(parse_shard(s).is_err(), "{s}");
        }
    }

    /// Whatever is forwarded or queued parses back to the same command.
    #[test]
    fn args_round_trip() {
        let target = Target {
            repo: "o/r".into(),
            base: Some("dev".into()),
            packages: vec!["a".into(), "b-c".into()],
            dir: Some("src-tauri".into()),
            no_pr: true,
        };
        let cmds = [
            Cmd::Add {
                target: target.clone(),
                shards: 6,
                on: Some("worker".into()),
            },
            Cmd::Add {
                target: Target {
                    repo: "o/r".into(),
                    base: None,
                    packages: vec![],
                    dir: None,
                    no_pr: false,
                },
                shards: 1,
                on: None,
            },
            Cmd::Run {
                target: target.clone(),
                shard: Some((2, 6)),
            },
            Cmd::Cancel { id: 7 },
            Cmd::Balance,
        ];
        for cmd in cmds {
            let args = cmd.to_args();
            let parsed =
                Cli::try_parse_from(std::iter::once("mutq".to_owned()).chain(args.clone()))
                    .unwrap_or_else(|e| panic!("{args:?}: {e}"));
            assert_eq!(parsed.command.to_args(), args);
        }
        assert_eq!(
            Cmd::Run {
                target,
                shard: Some((2, 6))
            }
            .to_args(),
            [
                "run",
                "o/r",
                "--base",
                "dev",
                "-p",
                "a",
                "-p",
                "b-c",
                "--dir",
                "src-tauri",
                "--no-pr",
                "--shard",
                "2/6"
            ]
        );
    }
}
