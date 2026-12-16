//! `hub build`: one Rust build spread over every machine (sccache-dist).
//!
//! The scheduler runs on the hub; desu, the worker and the desktop run build
//! servers. sccache (cargo's rustc-wrapper everywhere) sends each crate's
//! compile to a free server with the toolchain it uses, and links locally.
//! `hub join` writes the client half of the config (~/.config/sccache/config,
//! with the token). Without it, or with the scheduler out of reach, sccache
//! simply compiles here.

use std::process::{Command, ExitCode};

use anyhow::{Context, Result};

use crate::config::Config;
use crate::fleet;

fn sccache_config() -> std::path::PathBuf {
    std::env::var_os("SCCACHE_CONF")
        .map(Into::into)
        .unwrap_or_else(|| crate::util::home().join(".config/sccache/config"))
}

fn dist_status() -> String {
    Command::new("sccache")
        .arg("--dist-status")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

/// "2 build servers, 28 CPUs offered" out of sccache's status JSON, or why not.
fn describe(status: &str) -> String {
    let v: serde_json::Value = match serde_json::from_str(status) {
        Ok(v) => v,
        Err(_) if status.is_empty() => return "sccache is not running".into(),
        Err(_) => return status.to_owned(),
    };
    if let Some(s) = v.get("SchedulerStatus").and_then(|s| s.get(1)) {
        let n = |k: &str| s.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        return format!(
            "{} build servers, {} CPUs offered, {} jobs running",
            n("num_servers"),
            n("num_cpus"),
            n("in_progress")
        );
    }
    if v.get("Disabled").is_some() || status.contains("Disabled") {
        return "distributed builds are off (no scheduler configured: `hub join`)".into();
    }
    status.to_owned()
}

fn wake_builders(cfg: &Config) {
    for (name, node) in &cfg.nodes {
        // Every build server that can be woken: the sleeping worker, and a
        // desktop that is switched off (it has a MAC, so Wake-on-LAN starts it).
        // One that is already up answers at once.
        if node.builds && (node.sleeps || node.mac.is_some()) && *name != cfg.me {
            let cfg = cfg.clone();
            let name = name.clone();
            // Do not wait: the build starts now and each machine joins in once
            // it is up and has registered with the scheduler.
            std::thread::spawn(move || {
                if let Err(e) = fleet::wake(&cfg, &name, 120) {
                    eprintln!("hub: could not wake {name}: {e:#}");
                }
            });
        }
    }
}

pub fn status() -> Result<ExitCode> {
    println!("{}", describe(&dist_status()));
    Ok(ExitCode::SUCCESS)
}

pub fn build(cfg: &Config, cmd: &str, wake: bool, args: &[String]) -> Result<ExitCode> {
    if wake {
        wake_builders(cfg);
    }
    let conf = sccache_config();
    let has_dist = std::fs::read_to_string(&conf).is_ok_and(|c| c.contains("[dist"));
    if !has_dist {
        eprintln!(
            "hub: {} has no [dist] section (run `hub join`): building on this machine only",
            conf.display()
        );
    } else {
        let mut st = dist_status();
        if st.contains("Disabled") || st.is_empty() {
            // A server started before `hub join` never read the dist config.
            let _ = Command::new("sccache").arg("--stop-server").output();
            let _ = Command::new("sccache").arg("--start-server").output();
            st = dist_status();
        }
        eprintln!("hub: {}", describe(&st));
    }
    let status = Command::new("cargo")
        .arg(cmd)
        .args(args)
        .env("RUSTC_WRAPPER", "sccache")
        // sccache cannot cache or distribute incremental compiles.
        .env("CARGO_INCREMENTAL", "0")
        .status()
        .context("running cargo")?;
    Ok(crate::exit_code(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_lines() {
        let s = r#"{"SchedulerStatus":["http://desu:10600/",{"num_servers":3,"num_cpus":44,"in_progress":2}]}"#;
        assert_eq!(
            describe(s),
            "3 build servers, 44 CPUs offered, 2 jobs running"
        );
        assert!(describe("\"Disabled\"").contains("off"));
        assert_eq!(describe(""), "sccache is not running");
    }
}
