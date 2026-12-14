//! hub: one command for all of my machines, fused into one system.
//!
//! The same binary runs on every machine; $HUB_CONFIG (written per host by
//! nixos-config, home/hub.nix) says which machine this is and what the others
//! do. Commands that need the hub's state run there: from anywhere else they
//! are forwarded over Tailscale SSH.
//!
//! Called as `mutq`, it is `hub queue`.

mod build;
mod capacity;
mod cloud;
mod config;
mod deploy;
mod fleet;
mod http;
mod job;
mod join;
mod nodes;
mod profile;
mod pueue;
mod queue;
mod runner;
mod serve;
mod trustedboot;
mod util;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use config::Config;

#[derive(Parser)]
#[command(name = "hub", version, about = "One command for all of my machines")]
struct Cli {
    #[command(subcommand)]
    command: Top,
}

/// The same queue commands, called as `mutq`.
#[derive(Parser)]
#[command(
    name = "mutq",
    version,
    about = "The cargo-mutants queue (`hub queue`)"
)]
struct Mutq {
    #[command(subcommand)]
    command: queue::Cmd,
}

/// `hub capacity`: what each machine can give the fleet's builds.
#[derive(Subcommand)]
enum CapacityCmd {
    /// Every machine's free threads, as the hub has them (the default).
    Show,
    /// Measure this machine, report it, and write the files builds read.
    Daemon {
        /// Where sccache-cpus, capacity.json and prom/ go.
        #[arg(long, default_value = "/run/hub-capacity")]
        dir: PathBuf,
        /// Seconds between measurements.
        #[arg(long, default_value_t = 5)]
        interval: u64,
        /// The sccache-dist build server's cgroup (its own compiles do not
        /// count against what it offers). Repeatable.
        #[arg(long)]
        own: Vec<PathBuf>,
        /// Do not report to the hub (a machine that only sends builds away).
        #[arg(long)]
        no_report: bool,
        /// Keep this Nix builders file up to date from every machine's report.
        #[arg(long)]
        nix_machines: Option<PathBuf>,
        /// List sleeping builders too (they are woken when Nix connects).
        #[arg(long)]
        wake_sleepers: bool,
        /// The SSH key the builders file names.
        #[arg(long, default_value = "/var/lib/secrets/hub-builder.key")]
        key: String,
    },
    /// The Nix builders file this machine would use now.
    Machines {
        #[arg(long)]
        wake_sleepers: bool,
        #[arg(long, default_value = "/var/lib/secrets/hub-builder.key")]
        key: String,
    },
}

/// The cloud drives as the pool's cold tier (run on the hub, as root).
#[derive(Subcommand)]
enum CloudCmd {
    /// Move least recently used files from full local disks to the cloud.
    Tier {
        #[arg(long, default_value = "/etc/hub/cloud.json")]
        config: PathBuf,
        /// Say what would move, without moving it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Local disks, cloud space, and today's upload budget.
    Status {
        #[arg(long, default_value = "/etc/hub/cloud.json")]
        config: PathBuf,
    },
}

#[derive(Subcommand)]
enum Top {
    /// The cargo-mutants queue (also installed as `mutq`).
    #[command(subcommand, alias = "q")]
    Queue(queue::Cmd),
    /// The cloud drives as the pool's cold tier.
    #[command(subcommand)]
    Cloud(CloudCmd),
    /// Every machine: up, asleep or off, and its share of the queue.
    #[command(alias = "ls")]
    Nodes,
    /// Wake a sleeping node (Wake-on-LAN from the hub) and wait until it answers.
    Wake {
        node: String,
        /// Give up after this many seconds.
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
    /// Suspend this machine once it has been idle long enough (from a timer).
    Idle {
        /// Minutes without work before it suspends.
        #[arg(long, default_value_t = 30)]
        after: u64,
        /// A one-minute load above this counts as work.
        #[arg(long, default_value_t = 0.8)]
        load: f64,
        /// Where it keeps the time it went idle.
        #[arg(long, default_value = "/var/lib/hub/idle-since")]
        state: PathBuf,
        /// Say what it would do, without suspending.
        #[arg(long)]
        dry_run: bool,
    },
    /// Put the pushed nixos-config commit on a machine (default: this one).
    Deploy {
        node: Option<String>,
        /// Push the current branch first if the commit is not on origin.
        #[arg(long)]
        push: bool,
        /// Make it the boot default instead of switching now.
        #[arg(long)]
        boot: bool,
        /// Go back to the generation before the current one.
        #[arg(long, conflicts_with_all = ["push", "boot"])]
        rollback: bool,
    },
    /// What each machine can give the fleet's builds right now.
    Capacity {
        #[command(subcommand)]
        cmd: Option<CapacityCmd>,
    },
    /// One Rust build over every machine: `cargo build ARGS` with sccache-dist.
    Build {
        /// The cargo command (build, test, clippy, ...).
        #[arg(long, default_value = "build")]
        cmd: String,
        /// Do not wake build servers that are asleep or off.
        #[arg(long)]
        no_wake: bool,
        /// Only show the build servers.
        #[arg(long)]
        status: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// A machine's system log (collected on the hub, so even while it is off).
    Logs {
        node: String,
        #[arg(short, long)]
        follow: bool,
        #[arg(short = 'n', long)]
        lines: Option<u32>,
        #[arg(short, long)]
        unit: Option<String>,
        /// This boot only.
        #[arg(short, long)]
        boot: bool,
        #[arg(short = 'S', long)]
        since: Option<String>,
        #[arg(short, long)]
        priority: Option<String>,
        #[arg(short, long)]
        grep: Option<String>,
        /// Anything else for journalctl, after `--`.
        #[arg(last = true)]
        rest: Vec<String>,
    },
    /// The shared clipboard: one for all machines.
    #[command(subcommand)]
    Clip(ClipCmd),
    /// Send files to a machine (Taildrop), or with no --to, to i.desu.re.
    Send {
        #[arg(required = true)]
        files: Vec<String>,
        #[arg(short, long)]
        to: Option<String>,
    },
    /// A notification on every phone that follows the topic (ntfy.desu.re).
    Notify {
        #[arg(required = true)]
        message: Vec<String>,
        #[arg(short, long, default_value = "hub")]
        title: String,
        #[arg(long, default_value = "hub")]
        topic: String,
        /// 1 (min) to 5 (urgent).
        #[arg(short, long, default_value_t = 3)]
        priority: u8,
        /// ntfy tags/emoji, comma separated.
        #[arg(long, default_value = "")]
        tags: String,
    },
    /// Once per machine: collect its secrets from the hub (cache, builds, history).
    Join,
    /// Secure Boot with our keys, then TPM2 unlock: run once per step.
    TrustedBoot {
        #[arg(long, hide = true)]
        device: Option<String>,
        #[arg(long, hide = true, requires = "device")]
        pin: bool,
    },
    /// On the hub: the tailnet daemon (wake, shared clipboard).
    Serve {
        #[arg(long, default_value = "0.0.0.0:7480")]
        listen: String,
    },
    #[command(hide = true)]
    Handoff { host: String },
    #[command(hide = true)]
    DeployTarget {
        #[arg(long)]
        rev: String,
        #[arg(long)]
        host: String,
        #[arg(long)]
        boot: bool,
        #[arg(long)]
        ping: Option<String>,
    },
    #[command(hide = true)]
    DeployActivate {
        #[arg(long)]
        system: String,
        #[arg(long)]
        boot: bool,
        #[arg(long)]
        ping: Option<String>,
    },
    #[command(hide = true)]
    DeployStatus {
        #[arg(long)]
        since: u64,
    },
}

#[derive(Subcommand)]
enum ClipCmd {
    /// This machine's clipboard becomes the shared one (`-`: from stdin).
    Copy {
        #[arg(value_parser = ["-"])]
        stdin: Option<String>,
        /// With `-`: the content's mime type.
        #[arg(long = "type")]
        mime: Option<String>,
    },
    /// The shared clipboard becomes this machine's (`-`: to stdout).
    Paste {
        #[arg(value_parser = ["-"])]
        stdout: Option<String>,
    },
    /// What is on the shared clipboard.
    Show,
}

fn main() -> ExitCode {
    let called = std::env::args_os()
        .next()
        .and_then(|a| {
            Path::new(&a)
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    let command = if called.starts_with("mutq") {
        Top::Queue(Mutq::parse().command)
    } else {
        Cli::parse().command
    };
    let result = Config::load().and_then(|cfg| run(&cfg, &command));
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("hub: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cfg: &Config, cmd: &Top) -> Result<ExitCode> {
    match cmd {
        Top::Queue(q) => queue::dispatch(cfg, q),
        Top::Cloud(CloudCmd::Tier { config, dry_run }) => {
            cloud::tier(&cloud::load(config)?, *dry_run).map(|()| ExitCode::SUCCESS)
        }
        Top::Cloud(CloudCmd::Status { config }) => {
            cloud::status(&cloud::load(config)?).map(|()| ExitCode::SUCCESS)
        }
        Top::Nodes if !cfg.is_hub() => {
            forward(&cfg.hub_node().ssh, "hub", &["nodes".into()], false)
        }
        Top::Nodes => nodes::list(cfg).map(|()| ExitCode::SUCCESS),
        Top::Wake { node, timeout } => {
            fleet::wake(cfg, node, *timeout)?;
            println!("{node} is up");
            Ok(ExitCode::SUCCESS)
        }
        Top::Deploy {
            node,
            rollback: true,
            ..
        } => deploy::rollback(cfg, node.as_deref()),
        Top::Deploy {
            node, push, boot, ..
        } => deploy::deploy(cfg, node.as_deref(), *push, *boot),
        Top::DeployTarget {
            rev,
            host,
            boot,
            ping,
        } => deploy::target(cfg, rev, host, *boot, ping.as_deref()),
        Top::DeployActivate { system, boot, ping } => {
            deploy::activate(system, *boot, ping.as_deref())
        }
        Top::DeployStatus { since } => deploy::status(*since),
        Top::Capacity {
            cmd: None | Some(CapacityCmd::Show),
        } => capacity::show(cfg).map(|()| ExitCode::SUCCESS),
        Top::Capacity {
            cmd:
                Some(CapacityCmd::Daemon {
                    dir,
                    interval,
                    own,
                    no_report,
                    nix_machines,
                    wake_sleepers,
                    key,
                }),
        } => capacity::daemon(
            cfg,
            &capacity::DaemonArgs {
                dir,
                interval: Duration::from_secs((*interval).max(1)),
                own,
                report: !no_report,
                nix_machines: nix_machines.as_deref(),
                wake: *wake_sleepers,
                key,
            },
        )
        .map(|()| ExitCode::SUCCESS),
        Top::Capacity {
            cmd: Some(CapacityCmd::Machines { wake_sleepers, key }),
        } => {
            let seen = capacity::fetch(cfg)?;
            print!(
                "{}",
                capacity::nix_machines(cfg, &seen, *wake_sleepers, key)
            );
            Ok(ExitCode::SUCCESS)
        }
        Top::Build { status: true, .. } => build::status(),
        Top::Build {
            cmd, no_wake, args, ..
        } => build::build(cfg, cmd, !no_wake, args),
        Top::Logs {
            node,
            follow,
            lines,
            unit,
            boot,
            since,
            priority,
            grep,
            rest,
        } => fleet::logs(
            cfg,
            node,
            &fleet::LogArgs {
                follow: *follow,
                lines: *lines,
                unit: unit.as_deref(),
                boot: *boot,
                since: since.as_deref(),
                priority: priority.as_deref(),
                grep: grep.as_deref(),
                rest,
            },
        ),
        Top::Clip(ClipCmd::Copy { stdin, mime }) => {
            fleet::clip_copy(cfg, stdin.is_some(), mime.as_deref()).map(|()| ExitCode::SUCCESS)
        }
        Top::Clip(ClipCmd::Paste { stdout }) => {
            fleet::clip_paste(cfg, stdout.is_some()).map(|()| ExitCode::SUCCESS)
        }
        Top::Clip(ClipCmd::Show) => fleet::clip_show(cfg).map(|()| ExitCode::SUCCESS),
        Top::Send { files, to } => {
            fleet::send(cfg, files, to.as_deref()).map(|()| ExitCode::SUCCESS)
        }
        Top::Notify {
            message,
            title,
            topic,
            priority,
            tags,
        } => {
            let tags: Vec<&str> = tags.split(',').filter(|t| !t.is_empty()).collect();
            fleet::notify(cfg, topic, title, &message.join(" "), *priority, &tags)
                .map(|()| ExitCode::SUCCESS)
        }
        Top::Join => join::join(cfg).map(|()| ExitCode::SUCCESS),
        Top::Handoff { host } => {
            println!("{}", serde_json::to_string(&join::handoff(host)?)?);
            Ok(ExitCode::SUCCESS)
        }
        Top::TrustedBoot {
            device: Some(device),
            pin,
        } => trustedboot::run(device, *pin).map(|()| ExitCode::SUCCESS),
        Top::TrustedBoot { device: None, .. } => {
            trustedboot::start(cfg).map(|()| ExitCode::SUCCESS)
        }
        Top::Serve { listen } => serve::run(cfg, listen).map(|()| ExitCode::SUCCESS),
        Top::Idle {
            after,
            load,
            state,
            dry_run,
        } => nodes::idle(state, Duration::from_secs(after * 60), *load, !dry_run)
            .map(|()| ExitCode::SUCCESS),
    }
}

/// Run `program args` on another machine. Every argument was validated by
/// clap's parsers: the line goes through the far side's login shell.
pub fn forward(dest: &str, program: &str, args: &[String], tty: bool) -> Result<ExitCode> {
    let mut ssh = Command::new("ssh");
    if tty {
        ssh.arg("-t");
    }
    let status = ssh
        .arg(dest)
        .arg(program)
        .args(args)
        .status()
        .context("running ssh")?;
    Ok(exit_code(status))
}

pub fn exit_code(status: std::process::ExitStatus) -> ExitCode {
    ExitCode::from(status.code().map_or(1, |c| u8::try_from(c).unwrap_or(1)))
}
