//! `hub cloud`: the cloud as the pool's cold tier. rclone moves the bytes
//! (encrypted with rclone crypt) and mounts each cloud drive as a branch of
//! the mergerfs pool; this decides what moves and when.
//!
//! `tier` (nightly, as root): every local disk above the target fill level
//! sends its least recently used files, oldest first, to the cloud drive with
//! the most room, until it is back under the target. A file keeps its path in
//! the pool: it is copied, seen in the cloud mount with the same size, and only
//! then removed from the local disk. Uploads stay under a daily budget per
//! account (Google takes 750 GB a day).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub rclone: String,
    pub rclone_config: String,
    /// Flags for every upload (pacing, chunk size).
    #[serde(default)]
    pub rclone_flags: Vec<String>,
    /// Local disks the tiering may empty.
    pub local: Vec<Branch>,
    pub cloud: Vec<Cloud>,
    pub target_percent: u64,
    pub min_age_days: u64,
    pub min_size_bytes: u64,
    pub daily_bytes: u64,
    pub state: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Branch {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cloud {
    pub name: String,
    /// The crypt remote, e.g. `gdrive20:`.
    pub remote: String,
    /// Where `rclone mount` shows it (a branch of the pool).
    pub mount: PathBuf,
    /// The mount's remote control, e.g. `127.0.0.1:5581`.
    pub rc: String,
}

/// Bytes sent per cloud today, so the budget holds across runs.
#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    day: u64,
    sent: BTreeMap<String, u64>,
}

pub fn load(path: &Path) -> Result<Config> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

fn today() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / 86_400)
}

fn load_state(cfg: &Config) -> State {
    let s: State = std::fs::read_to_string(&cfg.state)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if s.day == today() {
        s
    } else {
        State {
            day: today(),
            sent: BTreeMap::new(),
        }
    }
}

fn save_state(cfg: &Config, s: &State) -> Result<()> {
    std::fs::write(&cfg.state, serde_json::to_string(s)?)
        .with_context(|| format!("writing {}", cfg.state.display()))
}

/// (size, used) of the filesystem holding `path`, in bytes.
fn usage(path: &Path) -> Result<(u64, u64)> {
    let out = Command::new("df")
        .args(["-B1", "--output=size,used"])
        .arg(path)
        .output()
        .context("running df")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let nums: Vec<u64> = text
        .lines()
        .nth(1)
        .unwrap_or("")
        .split_whitespace()
        .filter_map(|n| n.parse().ok())
        .collect();
    match nums[..] {
        [size, used] => Ok((size, used)),
        _ => bail!("df gave nothing for {}", path.display()),
    }
}

fn mounted(path: &Path) -> bool {
    let p = path.to_string_lossy();
    std::fs::read_to_string("/proc/mounts").is_ok_and(|m| {
        m.lines()
            .any(|l| l.split_whitespace().nth(1) == Some(p.as_ref()))
    })
}

#[derive(Deserialize)]
struct About {
    total: Option<u64>,
    used: Option<u64>,
    free: Option<u64>,
}

/// Free space on a cloud account.
fn cloud_free(cfg: &Config, c: &Cloud) -> Result<u64> {
    let out = Command::new(&cfg.rclone)
        .args(["about", "--json", "--config", &cfg.rclone_config, &c.remote])
        .output()
        .context("running rclone about")?;
    if !out.status.success() {
        bail!(
            "rclone about {}: {}",
            c.remote,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let a: About = serde_json::from_slice(&out.stdout).context("parsing rclone about")?;
    Ok(a.free.or_else(|| Some(a.total? - a.used?)).unwrap_or(0))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub rel: PathBuf,
    pub size: u64,
    /// Last read or written, seconds since the epoch.
    pub last: u64,
}

/// Every regular file under `root` that is big and old enough, least
/// recently used first. Other filesystems mounted inside are skipped.
fn candidates(root: &Path, min_size: u64, older_than: u64) -> Vec<Candidate> {
    let mounts: Vec<PathBuf> = std::fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1).map(PathBuf::from))
        .filter(|m| m.starts_with(root) && m != root)
        .collect();
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(md) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if md.is_dir() {
                if !mounts.contains(&p) {
                    stack.push(p);
                }
                continue;
            }
            if !md.is_file() || md.len() < min_size {
                continue;
            }
            let secs = |t: std::io::Result<SystemTime>| {
                t.ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs())
            };
            let last = secs(md.accessed()).max(secs(md.modified()));
            if last < older_than {
                let rel = p.strip_prefix(root).unwrap_or(&p).to_path_buf();
                out.push(Candidate {
                    rel,
                    size: md.len(),
                    last,
                });
            }
        }
    }
    out.sort_by_key(|c| (c.last, std::cmp::Reverse(c.size)));
    out
}

/// The least recently used files whose sizes add up to at least `need`.
pub fn pick(cands: &[Candidate], need: u64) -> Vec<Candidate> {
    let mut sum = 0;
    let mut out = Vec::new();
    for c in cands {
        if sum >= need {
            break;
        }
        sum += c.size;
        out.push(c.clone());
    }
    out
}

/// Which cloud takes a file: the one with the most room whose daily budget
/// still fits it.
pub fn choose(
    room: &BTreeMap<String, u64>,
    left: &BTreeMap<String, u64>,
    size: u64,
) -> Option<String> {
    room.iter()
        .filter(|(n, free)| **free >= size && left.get(*n).copied().unwrap_or(0) >= size)
        .max_by_key(|(_, free)| **free)
        .map(|(n, _)| n.clone())
}

fn upload(cfg: &Config, c: &Cloud, src: &Path, rel: &Path) -> Result<()> {
    let dest = format!("{}{}", c.remote, rel.to_string_lossy());
    let out = Command::new(&cfg.rclone)
        .args(["copyto", "--config", &cfg.rclone_config])
        .args(&cfg.rclone_flags)
        .arg(src)
        .arg(&dest)
        .output()
        .context("running rclone copyto")?;
    if !out.status.success() {
        bail!(
            "{}",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .last()
                .unwrap_or("rclone failed")
        );
    }
    Ok(())
}

/// Wait until the mount shows the file at its full size.
fn visible(cfg: &Config, c: &Cloud, rel: &Path, size: u64) -> bool {
    let dir = rel
        .parent()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    for _ in 0..12 {
        let _ = Command::new(&cfg.rclone)
            .args(["rc", "--url", &format!("http://{}/", c.rc), "vfs/refresh"])
            .arg(format!("dir={dir}"))
            .output();
        if std::fs::metadata(c.mount.join(rel)).is_ok_and(|m| m.len() == size) {
            return true;
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    false
}

pub fn tier(cfg: &Config, dry_run: bool) -> Result<()> {
    let mut state = load_state(cfg);
    let mut room = BTreeMap::new();
    for c in &cfg.cloud {
        if !mounted(&c.mount) {
            println!("{}: not mounted, skipped", c.name);
            continue;
        }
        match cloud_free(cfg, c) {
            Ok(free) => {
                room.insert(c.name.clone(), free);
            }
            Err(e) => println!("{}: {e:#}", c.name),
        }
    }
    let mut left: BTreeMap<String, u64> = room
        .keys()
        .map(|n| {
            let sent = state.sent.get(n).copied().unwrap_or(0);
            (n.clone(), cfg.daily_bytes.saturating_sub(sent))
        })
        .collect();
    if room.is_empty() {
        bail!("no cloud drive is available");
    }
    let cutoff = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .saturating_sub(cfg.min_age_days * 86_400);
    for b in &cfg.local {
        if !mounted(&b.path) {
            println!("{}: not mounted, skipped", b.name);
            continue;
        }
        let (size, used) = usage(&b.path)?;
        let target = size / 100 * cfg.target_percent;
        if used <= target {
            println!(
                "{}: {}% full, under the target",
                b.name,
                used * 100 / size.max(1)
            );
            continue;
        }
        let need = used - target;
        let plan = pick(&candidates(&b.path, cfg.min_size_bytes, cutoff), need);
        let planned: u64 = plan.iter().map(|c| c.size).sum();
        println!(
            "{}: {}% full; {} old files, {} GB, go to the cloud",
            b.name,
            used * 100 / size.max(1),
            plan.len(),
            planned / 1_000_000_000
        );
        let mut moved = 0u64;
        for f in &plan {
            let Some(to) = choose(&room, &left, f.size) else {
                println!("  no cloud room or budget left today");
                break;
            };
            if dry_run {
                println!(
                    "  would move {} ({} MB) to {to}",
                    f.rel.display(),
                    f.size / 1_000_000
                );
                *left.get_mut(&to).expect("known") -= f.size;
                continue;
            }
            let c = cfg.cloud.iter().find(|c| c.name == to).expect("known");
            let src = b.path.join(&f.rel);
            let before = std::fs::metadata(&src).ok().and_then(|m| m.modified().ok());
            if let Err(e) = upload(cfg, c, &src, &f.rel) {
                println!("  {}: {e:#}", f.rel.display());
                if format!("{e:#}").to_lowercase().contains("limit") {
                    // Google's daily cap: this account is done for today.
                    left.insert(to.clone(), 0);
                }
                continue;
            }
            *state.sent.entry(to.clone()).or_default() += f.size;
            *left.get_mut(&to).expect("known") = left[&to].saturating_sub(f.size);
            *room.get_mut(&to).expect("known") = room[&to].saturating_sub(f.size);
            save_state(cfg, &state)?;
            if !visible(cfg, c, &f.rel, f.size) {
                println!(
                    "  {}: uploaded, but the mount does not show it yet; kept locally",
                    f.rel.display()
                );
                continue;
            }
            // Changed while it uploaded: keep it; it goes again another night.
            let after = std::fs::metadata(&src).ok().and_then(|m| m.modified().ok());
            if before != after {
                println!(
                    "  {}: changed during the upload; kept locally",
                    f.rel.display()
                );
                continue;
            }
            std::fs::remove_file(&src).with_context(|| format!("removing {}", src.display()))?;
            moved += f.size;
        }
        if !dry_run {
            println!("  moved {} GB", moved / 1_000_000_000);
        }
    }
    Ok(())
}

pub fn status(cfg: &Config) -> Result<()> {
    let state = load_state(cfg);
    println!(
        "{:<10} {:>9} {:>9} {:>6}",
        "DISK", "SIZE GB", "USED GB", "FULL"
    );
    for b in &cfg.local {
        match usage(&b.path) {
            Ok((size, used)) if mounted(&b.path) => println!(
                "{:<10} {:>9} {:>9} {:>5}%",
                b.name,
                size / 1_000_000_000,
                used / 1_000_000_000,
                used * 100 / size.max(1)
            ),
            _ => println!("{:<10} not mounted", b.name),
        }
    }
    println!(
        "tier target: {}%, files untouched for {} days",
        cfg.target_percent, cfg.min_age_days
    );
    println!();
    println!("{:<10} {:>9} {:>12}", "CLOUD", "FREE GB", "SENT TODAY");
    for c in &cfg.cloud {
        let free = if mounted(&c.mount) {
            cloud_free(cfg, c)
                .map_or_else(|e| format!("{e:#}"), |f| (f / 1_000_000_000).to_string())
        } else {
            "not mounted".into()
        };
        let sent = state.sent.get(&c.name).copied().unwrap_or(0);
        println!("{:<10} {:>9} {:>9} GB", c.name, free, sent / 1_000_000_000);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(name: &str, size: u64, last: u64) -> Candidate {
        Candidate {
            rel: name.into(),
            size,
            last,
        }
    }

    #[test]
    fn picks_oldest_until_enough() {
        let cands = [c("a", 10, 1), c("b", 5, 2), c("c", 50, 3)];
        let names = |v: Vec<Candidate>| v.into_iter().map(|c| c.rel).collect::<Vec<_>>();
        assert_eq!(names(pick(&cands, 12)), [PathBuf::from("a"), "b".into()]);
        assert_eq!(names(pick(&cands, 10)), [PathBuf::from("a")]);
        assert!(pick(&cands, 0).is_empty());
        assert_eq!(pick(&cands, 1000).len(), 3);
    }

    #[test]
    fn chooses_room_within_budget() {
        let room = BTreeMap::from([("big".to_owned(), 100), ("small".to_owned(), 20)]);
        let left = BTreeMap::from([("big".to_owned(), 5), ("small".to_owned(), 50)]);
        // big has room but no budget left for 10.
        assert_eq!(choose(&room, &left, 10).as_deref(), Some("small"));
        assert_eq!(choose(&room, &left, 3).as_deref(), Some("big"));
        assert_eq!(choose(&room, &left, 30), None);
    }

    #[test]
    fn finds_old_big_files() {
        let dir = std::env::temp_dir().join(format!("hub-cloud-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/big"), vec![0u8; 2048]).unwrap();
        std::fs::write(dir.join("small"), b"x").unwrap();
        let far_future = u64::MAX;
        let found = candidates(&dir, 1024, far_future);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].rel, PathBuf::from("sub/big"));
        assert!(candidates(&dir, 1024, 0).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
