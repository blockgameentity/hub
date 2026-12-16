//! `hub capacity`: what each machine can give the fleet's builds right now.
//!
//! Every build machine measures, every few seconds, the CPU threads it has
//! free below its ceiling (the share of its threads the fleet may fill: a
//! server keeps some for its services), once for each kind of build:
//!
//!   nix      Nix builds come first. Work at idle priority (niced: sccache-dist
//!            compiles, background jobs) gives way to them, so it counts as free;
//!            everything else, Nix builds included, counts as busy.
//!   sccache  `hub build`'s compiles take what nothing else wants: everything
//!            counts as busy except those compiles themselves (the scheduler
//!            already counts the jobs it gave out).
//!
//! The daemon reports to `hub serve` on the hub, offers the sccache-dist
//! scheduler its sccache share (a file the patched build server reads at every
//! heartbeat), and leaves a metric for Prometheus. A machine that sends its
//! Nix builds away writes its builders file from every machine's report: each
//! builder gets job slots and a speed factor from its free threads (times how
//! fast they are), so Nix spreads the work in proportion to what each one can
//! give, and a busy machine drops out until it has room again.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::http;

/// A report older than this means the machine is asleep or off.
pub const FRESH: Duration = Duration::from_secs(60);
/// How quickly the averages follow the load (exponential time constants):
/// what takes room away counts within seconds, what gives it back only once
/// it has lasted, so a build never lands on a machine that just got busy and
/// a short lull does not draw a crowd.
const SMOOTHING_FAST: Duration = Duration::from_secs(5);
const SMOOTHING_SLOW: Duration = Duration::from_secs(20);

/// Move an average from `prev` toward `new` over `dt`: quickly when it rises
/// and `fast_up`, or when it falls and not `fast_up`; slowly otherwise.
fn follow(prev: f64, new: f64, dt: Duration, fast_up: bool) -> f64 {
    let fast = (new > prev) == fast_up;
    let tau = if fast { SMOOTHING_FAST } else { SMOOTHING_SLOW };
    let a = 1.0 - (-dt.as_secs_f64() / tau.as_secs_f64()).exp();
    prev + a * (new - prev)
}
/// Free threads per Nix job slot: a derivation's build runs several at once.
const THREADS_PER_JOB: f64 = 4.0;
/// A builder with fewer free threads than this gets no Nix builds.
const MIN_FREE: f64 = 1.0;

/// One machine's report, as `hub serve` keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// Its CPU threads.
    pub cores: u32,
    /// The threads the fleet's builds may fill (cores × ceiling).
    pub limit: f64,
    /// Threads free for Nix builds.
    pub nix_free: f64,
    /// Threads free for sccache-dist compiles.
    pub sccache_free: f64,
}

impl Report {
    fn check(&self) -> Result<()> {
        let ok = |x: f64| x.is_finite() && x >= 0.0 && x <= f64::from(self.cores);
        if self.cores == 0 || !ok(self.limit) || !ok(self.nix_free) || !ok(self.sccache_free) {
            bail!("an impossible report: {self:?}");
        }
        Ok(())
    }
}

/// A report as `GET /capacity` hands it out: with its age.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    #[serde(flatten)]
    pub report: Report,
    /// Seconds since it came in.
    pub age: u64,
}

/// What `hub serve` remembers: the last report from each machine.
#[derive(Default)]
pub struct Board(std::sync::Mutex<BTreeMap<String, (Instant, Report)>>);

impl Board {
    pub fn put(&self, node: &str, body: &[u8]) -> Result<()> {
        let report: Report = serde_json::from_slice(body).context("the body is not a report")?;
        report.check()?;
        self.0
            .lock()
            .unwrap()
            .insert(node.to_owned(), (Instant::now(), report));
        Ok(())
    }

    pub fn json(&self) -> Vec<u8> {
        let board = self.0.lock().unwrap();
        let all: BTreeMap<&String, Seen> = board
            .iter()
            .map(|(name, (at, report))| {
                let age = at.elapsed().as_secs();
                (
                    name,
                    Seen {
                        report: *report,
                        age,
                    },
                )
            })
            .collect();
        serde_json::to_vec(&all).unwrap_or_default()
    }
}

// --- measuring

/// CPU time from /proc/stat: all of it, the busy part, and the part spent by
/// niced (idle-priority) processes. Any unit: only ratios are used.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct CpuTimes {
    total: u64,
    busy: u64,
    nice: u64,
}

/// The aggregate `cpu` line and the number of `cpuN` lines (online threads).
fn parse_stat(text: &str) -> Result<(CpuTimes, u32)> {
    let mut times = None;
    let mut cores = 0;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("cpu") => {
                // user nice system idle iowait irq softirq steal (guest time
                // is already inside user and nice).
                let v: Vec<u64> = fields.take(8).map(|f| f.parse().unwrap_or(0)).collect();
                if v.len() < 5 {
                    bail!("a short cpu line in /proc/stat: {line:?}");
                }
                let total: u64 = v.iter().sum();
                let idle = v[3] + v[4];
                times = Some(CpuTimes {
                    total,
                    busy: total - idle,
                    nice: v[1],
                });
            }
            Some(name) if name.starts_with("cpu") && name[3..].parse::<u32>().is_ok() => {
                cores += 1;
            }
            _ => {}
        }
    }
    let times = times.context("no cpu line in /proc/stat")?;
    if cores == 0 {
        bail!("no cpuN lines in /proc/stat");
    }
    Ok((times, cores))
}

/// CPU microseconds a cgroup (with everything under it) has used; 0 when it
/// does not exist (its service is not running).
fn cgroup_usec(dir: &Path) -> u64 {
    std::fs::read_to_string(dir.join("cpu.stat"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse().ok())
        })
        .unwrap_or(0)
}

/// Threads busy, over one interval.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Busy {
    /// Everything.
    pub all: f64,
    /// Everything but niced (idle-priority) work.
    pub normal: f64,
    /// The sccache-dist build server itself.
    pub own: f64,
}

/// What is free under `limit` threads, given what is busy.
pub fn free(limit: f64, busy: Busy) -> (f64, f64) {
    let others = (busy.all - busy.own).max(0.0);
    let nix = (limit - busy.normal).clamp(0.0, limit);
    let sccache = (limit - others).clamp(0.0, limit);
    (nix, sccache)
}

/// Samples /proc/stat and the build server's cgroups, and keeps the
/// averages.
struct Meter {
    own: Vec<PathBuf>,
    cores: u32,
    last: (Instant, CpuTimes, u64),
    avg: Option<Busy>,
}

impl Meter {
    fn new(own: Vec<PathBuf>) -> Result<Meter> {
        let (times, cores) = parse_stat(&std::fs::read_to_string("/proc/stat")?)?;
        let own_usec = own.iter().map(|d| cgroup_usec(d)).sum();
        Ok(Meter {
            own,
            cores,
            last: (Instant::now(), times, own_usec),
            avg: None,
        })
    }

    fn sample(&mut self) -> Result<Busy> {
        let (times, cores) = parse_stat(&std::fs::read_to_string("/proc/stat")?)?;
        let own_usec: u64 = self.own.iter().map(|d| cgroup_usec(d)).sum();
        let now = Instant::now();
        let (then, prev, prev_own) = self.last;
        self.last = (now, times, own_usec);
        self.cores = cores;
        let total = times.total.saturating_sub(prev.total).max(1) as f64;
        let n = f64::from(cores);
        let all = times.busy.saturating_sub(prev.busy) as f64 / total * n;
        let nice = times.nice.saturating_sub(prev.nice) as f64 / total * n;
        let wall = now.duration_since(then).as_micros().max(1) as f64;
        let own = (own_usec.saturating_sub(prev_own) as f64 / wall).min(all);
        let now_busy = Busy {
            all,
            normal: (all - nice).max(0.0),
            own,
        };
        let dt = now.duration_since(then);
        let avg = match self.avg {
            None => now_busy,
            // Load that takes room away counts at once; room comes back slowly.
            // (`own` gives room: the other way round.)
            Some(p) => Busy {
                all: follow(p.all, now_busy.all, dt, true),
                normal: follow(p.normal, now_busy.normal, dt, true),
                own: follow(p.own, now_busy.own, dt, false),
            },
        };
        self.avg = Some(avg);
        Ok(avg)
    }
}

// --- the Nix builders file

/// One builder line per machine that has room, for `name`'s builders file.
/// `seen`: the hub's reports. `wake`: also list sleeping builders (they are
/// woken when Nix connects), at what they offer when idle.
pub fn nix_machines(cfg: &Config, seen: &BTreeMap<String, Seen>, wake: bool, key: &str) -> String {
    // Big builds (big-parallel: compilers, kernels, browsers) leave this
    // machine only for a builder that can give at least half of what it has.
    let me_threads = cfg
        .me_node()
        .and_then(|n| n.threads)
        .or_else(|| seen.get(&cfg.me).map(|s| s.report.cores))
        .unwrap_or(1);
    let me_weight = f64::from(me_threads) * cfg.me_node().map_or(1.0, |n| n.speed());
    let mut out = String::new();
    for (name, node) in &cfg.nodes {
        if !node.nix_builder || *name == cfg.me {
            continue;
        }
        let free = match seen.get(name) {
            Some(s) if s.age <= FRESH.as_secs() => s.report.nix_free,
            // Asleep: idle, so all it may give, once it is woken.
            Some(s) if node.sleeps && wake => s.report.limit,
            None if node.sleeps && wake => match node.threads {
                Some(t) => f64::from(t) * node.ceiling(),
                None => continue,
            },
            _ => continue,
        };
        if free < MIN_FREE {
            continue;
        }
        let jobs = ((free / THREADS_PER_JOB).round() as u32).max(1);
        let speed = free * node.speed();
        let features = if speed >= me_weight / 2.0 {
            "big-parallel"
        } else {
            "-"
        };
        out.push_str(&format!(
            "ssh-ng://nix-ssh@hub-{name} x86_64-linux {key} {jobs} {speed:.2} {features} - -\n"
        ));
    }
    out
}

// --- talking to the hub

fn serve_url(cfg: &Config) -> Result<&str> {
    cfg.services
        .serve
        .as_deref()
        .context("no hub serve URL in the config")
}

pub fn fetch(cfg: &Config) -> Result<BTreeMap<String, Seen>> {
    let url = format!("{}/capacity", serve_url(cfg)?);
    let r = http::request("GET", &url, &[], &[], Duration::from_secs(10))?;
    if r.status != 200 {
        bail!(
            "{url}: {} {}",
            r.status,
            String::from_utf8_lossy(&r.body).trim()
        );
    }
    serde_json::from_slice(&r.body).with_context(|| format!("parsing {url}"))
}

fn send(cfg: &Config, report: &Report) -> Result<()> {
    let url = format!("{}/capacity/{}", serve_url(cfg)?, cfg.me);
    let body = serde_json::to_vec(report)?;
    let r = http::request(
        "PUT",
        &url,
        &[("Content-Type", "application/json")],
        &body,
        Duration::from_secs(10),
    )?;
    if r.status != 200 {
        bail!(
            "{url}: {} {}",
            r.status,
            String::from_utf8_lossy(&r.body).trim()
        );
    }
    Ok(())
}

/// Write `path` whole or not at all (readers never see half a file).
fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, data).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

fn age(path: &Path) -> Option<Duration> {
    let m = std::fs::metadata(path).ok()?.modified().ok()?;
    SystemTime::now().duration_since(m).ok()
}

fn prometheus(r: &Report) -> String {
    format!(
        "# HELP hub_build_free_threads CPU threads free for the fleet's builds (hub capacity).\n\
         # TYPE hub_build_free_threads gauge\n\
         hub_build_free_threads{{kind=\"nix\"}} {:.2}\n\
         hub_build_free_threads{{kind=\"sccache\"}} {:.2}\n\
         # HELP hub_build_limit_threads CPU threads the fleet's builds may fill.\n\
         # TYPE hub_build_limit_threads gauge\n\
         hub_build_limit_threads {:.2}\n",
        r.nix_free, r.sccache_free, r.limit
    )
}

pub struct DaemonArgs<'a> {
    pub dir: &'a Path,
    pub interval: Duration,
    pub own: &'a [PathBuf],
    pub report: bool,
    pub nix_machines: Option<&'a Path>,
    pub wake: bool,
    pub key: &'a str,
}

/// `hub capacity daemon`: measure, report and write, until stopped.
pub fn daemon(cfg: &Config, a: &DaemonArgs) -> Result<()> {
    let ceiling = cfg.me_node().map_or(1.0, |n| n.ceiling());
    let mut meter = Meter::new(a.own.to_vec())?;
    std::fs::create_dir_all(a.dir).with_context(|| format!("creating {}", a.dir.display()))?;
    let every = |period: Duration| {
        (period.as_secs_f64() / a.interval.as_secs_f64())
            .ceil()
            .max(1.0) as u64
    };
    let (report_every, machines_every) = (
        every(Duration::from_secs(15)),
        every(Duration::from_secs(30)),
    );
    eprintln!(
        "hub: capacity of {} ({} threads, ceiling {:.0}%)",
        cfg.me,
        meter.cores,
        ceiling * 100.0
    );
    let mut failing = false;
    for tick in 0u64.. {
        std::thread::sleep(a.interval);
        let busy = meter.sample()?;
        let limit = f64::from(meter.cores) * ceiling;
        let (nix_free, sccache_free) = free(limit, busy);
        let report = Report {
            cores: meter.cores,
            limit,
            nix_free,
            sccache_free,
        };
        // The build server offers whole threads; 0 asks for no new jobs.
        write_atomic(
            &a.dir.join("sccache-cpus"),
            format!("{}\n", sccache_free.floor() as u64).as_bytes(),
        )?;
        write_atomic(&a.dir.join("capacity.json"), &serde_json::to_vec(&report)?)?;
        let prom = a.dir.join("prom");
        std::fs::create_dir_all(&prom)?;
        write_atomic(
            &prom.join("hub_capacity.prom"),
            prometheus(&report).as_bytes(),
        )?;

        if a.report && tick % report_every == 0 {
            match send(cfg, &report) {
                Ok(()) if failing => {
                    eprintln!("hub: reporting to the hub again");
                    failing = false;
                }
                Ok(()) => {}
                Err(e) if !failing => {
                    eprintln!("hub: cannot report to the hub: {e:#}");
                    failing = true;
                }
                Err(_) => {}
            }
        }
        if let Some(path) = a.nix_machines
            && tick % machines_every == 0
        {
            match fetch(cfg) {
                Ok(seen) => write_atomic(path, nix_machines(cfg, &seen, a.wake, a.key).as_bytes())?,
                // The hub is away: keep the last file for a while, then fall
                // back to the sleeping builders alone (they are woken).
                Err(e) => {
                    if age(path).is_none_or(|t| t > Duration::from_secs(300)) {
                        eprintln!("hub: no capacity from the hub ({e:#}): builders by config");
                        write_atomic(
                            path,
                            nix_machines(cfg, &BTreeMap::new(), a.wake, a.key).as_bytes(),
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// `hub capacity`: every machine's free threads, as the hub has them.
pub fn show(cfg: &Config) -> Result<()> {
    let seen = fetch(cfg)?;
    println!(
        "{:<10} {:>7} {:>7} {:>9} {:>9} {:>6}  SEEN",
        "NODE", "THREADS", "LIMIT", "NIX FREE", "SCCACHE", "SPEED"
    );
    for (name, node) in &cfg.nodes {
        let speed = format!("{:.2}", node.speed());
        match seen.get(name) {
            Some(s) => {
                let r = &s.report;
                let when = if s.age <= FRESH.as_secs() {
                    format!("{}s ago", s.age)
                } else {
                    format!("{}m ago (asleep or off)", s.age / 60)
                };
                println!(
                    "{name:<10} {:>7} {:>7.1} {:>9.1} {:>9.1} {speed:>6}  {when}",
                    r.cores, r.limit, r.nix_free, r.sccache_free
                );
            }
            None => println!(
                "{name:<10} {:>7} {:>7} {:>9} {:>9} {speed:>6}  never",
                "-", "-", "-", "-"
            ),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Node, Services};

    #[test]
    fn stat() {
        let text = "cpu  100 50 30 800 20 0 0 0 0 0\ncpu0 1 2 3 4 5 6 7 8 0 0\ncpu1 1 2 3 4 5 6 7 8 0 0\nintr 1\n";
        let (t, cores) = parse_stat(text).unwrap();
        assert_eq!(cores, 2);
        assert_eq!(
            t,
            CpuTimes {
                total: 1000,
                busy: 180,
                nice: 50
            }
        );
    }

    #[test]
    fn nix_comes_first_sccache_takes_the_rest() {
        // 12 threads, 80%: 9.6. Services use 2, idle-priority work 5, of
        // which 3 are our own sccache compiles.
        let busy = Busy {
            all: 7.0,
            normal: 2.0,
            own: 3.0,
        };
        let (nix, sccache) = free(9.6, busy);
        assert!((nix - 7.6).abs() < 1e-9, "{nix}");
        assert!((sccache - 5.6).abs() < 1e-9, "{sccache}");
        // Over the limit: nothing, never below zero.
        let (nix, sccache) = free(
            9.6,
            Busy {
                all: 12.0,
                normal: 11.0,
                own: 0.0,
            },
        );
        assert_eq!((nix, sccache), (0.0, 0.0));
    }

    fn node(threads: u32, speed: f64, ceiling: f64, sleeps: bool) -> Node {
        Node {
            ssh: "desu@x".into(),
            nix_builder: true,
            sleeps,
            threads: Some(threads),
            speed: Some(speed),
            ceiling: Some(ceiling),
            ..Node::default()
        }
    }

    fn fleet(me: &str) -> Config {
        let mut nodes = BTreeMap::new();
        nodes.insert("desu".into(), node(12, 0.78, 0.8, false));
        nodes.insert("desktop".into(), node(28, 1.0, 1.0, false));
        nodes.insert("worker".into(), node(4, 0.3, 1.0, true));
        nodes.insert(
            "laptop".into(),
            Node {
                ssh: "desu@laptop".into(),
                threads: Some(16),
                speed: Some(0.55),
                ..Node::default()
            },
        );
        Config {
            me: me.into(),
            hub: "desu".into(),
            nodes,
            services: Services::default(),
            host: Default::default(),
        }
    }

    fn seen(cores: u32, limit: f64, nix_free: f64, age: u64) -> Seen {
        Seen {
            report: Report {
                cores,
                limit,
                nix_free,
                sccache_free: 0.0,
            },
            age,
        }
    }

    #[test]
    fn builders_follow_free_threads() {
        let cfg = fleet("laptop");
        let mut s = BTreeMap::new();
        s.insert("desu".to_owned(), seen(12, 9.6, 9.6, 5));
        s.insert("desktop".to_owned(), seen(28, 28.0, 3.0, 5)); // someone is gaming
        s.insert("worker".to_owned(), seen(4, 4.0, 0.2, 5)); // a background job
        let m = nix_machines(&cfg, &s, true, "/k");
        assert_eq!(
            m,
            "ssh-ng://nix-ssh@hub-desktop x86_64-linux /k 1 3.00 - - -\n\
             ssh-ng://nix-ssh@hub-desu x86_64-linux /k 2 7.49 big-parallel - -\n"
        );
    }

    #[test]
    fn sleepers_only_when_waking() {
        let cfg = fleet("laptop");
        let mut s = BTreeMap::new();
        s.insert("worker".to_owned(), seen(4, 4.0, 0.0, 3600));
        s.insert("desktop".to_owned(), seen(28, 28.0, 28.0, 3600)); // off: no wake for it
        let m = nix_machines(&cfg, &s, true, "/k");
        assert_eq!(
            m,
            "ssh-ng://nix-ssh@hub-worker x86_64-linux /k 1 1.20 - - -\n"
        );
        assert_eq!(nix_machines(&cfg, &s, false, "/k"), "");
        // Never reported: its configured threads.
        assert_eq!(
            nix_machines(&cfg, &BTreeMap::new(), true, "/k"),
            "ssh-ng://nix-ssh@hub-worker x86_64-linux /k 1 1.20 - - -\n"
        );
    }

    #[test]
    fn big_builds_stay_on_the_big_machine() {
        let cfg = fleet("desktop");
        let mut s = BTreeMap::new();
        s.insert("desu".to_owned(), seen(12, 9.6, 9.6, 5));
        let m = nix_machines(&cfg, &s, false, "/k");
        // 7.49 < 28 / 2: desu takes the desktop's small builds only.
        assert_eq!(
            m,
            "ssh-ng://nix-ssh@hub-desu x86_64-linux /k 2 7.49 - - -\n"
        );
    }

    #[test]
    fn busy_rises_fast_and_falls_slowly() {
        let dt = Duration::from_secs(5);
        // Load from 0 to 10: most of the way within 5s.
        assert!(follow(0.0, 10.0, dt, true) > 6.0);
        // Load from 10 to 0: only a little way.
        assert!(follow(10.0, 0.0, dt, true) > 7.0);
        // Our own compiles (which give room) the other way round.
        assert!(follow(0.0, 10.0, dt, false) < 3.0);
        assert!(follow(10.0, 0.0, dt, false) < 4.0);
    }

    #[test]
    fn board_rejects_nonsense() {
        let b = Board::default();
        assert!(
            b.put(
                "desu",
                br#"{"cores":12,"limit":9.6,"nix_free":3,"sccache_free":2}"#
            )
            .is_ok()
        );
        assert!(
            b.put(
                "desu",
                br#"{"cores":12,"limit":9.6,"nix_free":30,"sccache_free":2}"#
            )
            .is_err()
        );
        assert!(b.put("desu", b"nope").is_err());
        let all: BTreeMap<String, Seen> = serde_json::from_slice(&b.json()).unwrap();
        assert_eq!(all["desu"].report.cores, 12);
    }
}
