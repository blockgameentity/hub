//! hub: one command for all of my machines, fused into one system.
//!
//! The same binary runs on every machine; $HUB_CONFIG (written per host by
//! nixos-config, home/hub.nix) says which machine this is and what the others
//! do. Commands that need the hub's state run there: from anywhere else they
//! are forwarded over Tailscale SSH.
//!
//! Called as `mutq`, it is `hub queue`.

mod cloud;
mod config;
mod job;
mod nodes;
mod profile;
mod pueue;
mod queue;
mod runner;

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
        Top::Wake { node, timeout } if !cfg.is_hub() => forward(
            &cfg.hub_node().ssh,
            "hub",
            &[
                "wake".into(),
                node.clone(),
                "--timeout".into(),
                timeout.to_string(),
            ],
            false,
        ),
        Top::Wake { node, timeout } => {
            let n = cfg.node(node)?;
            if nodes::wake_and_wait(node, n, Duration::from_secs(*timeout))? {
                println!("{node} is up");
                Ok(ExitCode::SUCCESS)
            } else {
                anyhow::bail!("{node} did not come up within {timeout}s")
            }
        }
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
