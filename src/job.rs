//! One queued job: clone, mutation-test, let Claude Code fix the tests,
//! mutation-test again, open a pull request.
//!
//! The work tree is deleted after a job that finishes (PR opened, or nothing
//! to change) and kept after one that fails, so it can be inspected. The
//! reports are copied to ~/mutq/reports either way.
//!
//! A job does not die of one bad test run. When the unmutated tree fails its
//! tests (cargo-mutants exit 4, often a slow test timing out on a busy
//! server), the baseline runs again; tests that fail again, if there are
//! only a few, are left out of the job (and the PR says so).

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::profile::Profile;
use crate::runner::{Paths, Runner};

const PROMPT: &str = include_str!("prompt.md");

/// At most this many tests that fail with no mutation are left out of a job;
/// more than that is a broken branch, not a flaky test.
const MAX_SKIPPED: usize = 5;

/// What Claude may do without asking, which in print mode means at all.
/// Read-only shell commands are allowed by Claude Code itself; everything
/// else, git and network tools included, is refused. Committing, pushing and
/// opening the PR are done here, not by the model.
const ALLOWED_TOOLS: &[&str] = &[
    "Read",
    "Glob",
    "Grep",
    "Edit",
    "MultiEdit",
    "Write",
    "TodoWrite",
    "Bash(cargo *)",
];

/// Which part of the repo a job covers.
#[derive(Default, Clone)]
pub struct Scope {
    pub packages: Vec<String>,
    /// cargo-mutants `--shard K/N`.
    pub shard: Option<(u32, u32)>,
    /// Workspace directory inside the repo (overrides the profile's).
    pub dir: Option<String>,
    /// Stop before committing; keep the work tree.
    pub no_pr: bool,
}

impl Scope {
    /// Arguments that select the mutants, for every cargo-mutants run.
    fn package_args(&self) -> Vec<String> {
        self.packages
            .iter()
            .flat_map(|p| ["-p".to_owned(), p.clone()])
            .collect()
    }

    /// "ew-api, shard 2/6" or "" for a whole repo.
    fn describe(&self) -> String {
        let mut parts: Vec<String> = self.packages.clone();
        if let Some((k, n)) = self.shard {
            parts.push(format!("shard {k}/{n}"));
        }
        parts.join(", ")
    }
}

#[derive(Default, Clone, Copy)]
struct Counts {
    caught: usize,
    missed: usize,
    timeout: usize,
    unviable: usize,
}

struct Job {
    repo: String,
    scope: Scope,
    profile: Profile,
    work: PathBuf,
    /// The workspace being tested: the work tree, or `dir` inside it.
    krate: PathBuf,
    root: PathBuf,
    name: String,
    reports: PathBuf,
    token: String,
    nix_config: String,
    jobs: String,
    runner: Option<Runner>,
    /// Tests left out: they fail in the unmutated tree, twice.
    skip: Vec<String>,
}

pub fn run(repo: &str, base: Option<&str>, scope: Scope) -> Result<()> {
    let home = PathBuf::from(std::env::var("HOME").context("HOME is not set")?);
    let root = std::env::var_os("MUTQ_DIR").map_or_else(|| home.join("mutq"), PathBuf::from);
    let stamp = capture(Command::new("date").arg("+%Y%m%d-%H%M%S"))?;
    let mut name = format!("{}-{stamp}", repo.replace('/', "__"));
    if let Some((k, _)) = scope.shard {
        name.push_str(&format!("-s{k}"));
    }
    let profile = Profile::find(repo)?;
    let dir = scope.dir.clone().or_else(|| profile.dir.clone());
    if let Some(d) = &dir
        && (d.starts_with('/') || d.split('/').any(|c| c == ".."))
    {
        bail!("dir must be a relative path inside the repo: {d:?}");
    }
    let work = root.join("work").join(&name);
    let krate = dir.as_ref().map_or_else(|| work.clone(), |d| work.join(d));
    let reports = root.join("reports").join(&name);
    fs::create_dir_all(&reports)?;

    // gh's token: for private flake inputs in a dev shell, and for private git
    // dependencies when cargo runs in a container. git on the host
    // authenticates through gh's credential helper (home/shared.nix).
    let token = capture(Command::new("gh").args(["auth", "token"]))
        .context("gh is not logged in on this machine; run `gh auth login` once")?;
    let mut nix_config = std::env::var("NIX_CONFIG").unwrap_or_default();
    nix_config.push_str(&format!("\naccess-tokens = github.com={token}\n"));

    let mut job = Job {
        repo: repo.to_owned(),
        scope,
        profile,
        work,
        krate,
        root,
        name,
        reports,
        token,
        nix_config,
        jobs: std::env::var("MUTQ_JOBS").unwrap_or_else(|_| "4".into()),
        runner: None,
        skip: Vec::new(),
    };
    let result = job.go(base, &stamp);
    // Containers go before the work tree they mount.
    job.runner = None;
    match result {
        Ok(()) if job.scope.no_pr => {
            println!("work tree kept at {}", job.work.display());
            Ok(())
        }
        Ok(()) => {
            let _ = fs::remove_dir_all(&job.work);
            Ok(())
        }
        Err(e) => {
            job.save_reports();
            Err(e.context(format!("work tree kept at {}", job.work.display())))
        }
    }
}

impl Job {
    fn go(&mut self, base: Option<&str>, stamp: &str) -> Result<()> {
        step(&format!("cloning {}", self.repo));
        let work = self.work.to_str().context("non-UTF-8 work path")?;
        // GitHub has its moments: three tries, a minute apart.
        let mut tries = 0;
        loop {
            let _ = fs::remove_dir_all(&self.work);
            match check(
                Command::new("gh").args(["repo", "clone", &self.repo, work, "--", "--quiet"]),
            ) {
                Ok(()) => break,
                Err(e) if tries < 2 => {
                    tries += 1;
                    println!("{e:#}; trying again in a minute");
                    std::thread::sleep(std::time::Duration::from_secs(60));
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(b) = base {
            check(&mut self.git(&["checkout", "--quiet", b]))?;
        }
        // Vendored C/C++ sources are often submodules (gh does not clone them).
        check(&mut self.git(&["submodule", "update", "--init", "--recursive", "--quiet"]))?;
        let base = capture(&mut self.git(&["rev-parse", "--abbrev-ref", "HEAD"]))?;
        if !self.krate.join("Cargo.toml").exists() {
            bail!(
                "{} has no Cargo.toml in {}",
                self.repo,
                self.krate.display()
            );
        }
        // Reports live in the tree for Claude to read; never commit them.
        let exclude = self.work.join(".git/info/exclude");
        let mut ex = fs::read_to_string(&exclude).unwrap_or_default();
        ex.push_str("\n.mutq/\n");
        fs::write(&exclude, ex)?;
        // cargo mutants creates its --output directory but not the parent.
        fs::create_dir_all(self.krate.join(".mutq"))?;
        let branch = match self.scope.shard {
            Some((k, _)) => format!("mutq/{stamp}-s{k}"),
            None => format!("mutq/{stamp}"),
        };
        check(&mut self.git(&["switch", "--quiet", "-c", &branch]))?;

        if self.profile.container.is_some() || !self.profile.services.is_empty() {
            step("starting containers");
        }
        let shell = if self.profile.container.is_none() {
            self.dev_shell()?
        } else {
            Vec::new()
        };
        let at = Paths {
            job: &self.name,
            work: &self.work,
            krate: &self.krate,
            root: &self.root,
        };
        self.runner = Some(Runner::start(
            &self.profile,
            &at,
            &self.token,
            shell,
            vec![("NIX_CONFIG".into(), self.nix_config.clone())],
        )?);

        step("cargo mutants (before)");
        let before = self.before()?;
        println!("{}", before.line());
        if before.missed == 0 && before.caught == 0 {
            step("no viable mutants in scope; nothing to do");
            self.save_reports();
            return Ok(());
        }

        step("claude");
        self.claude(&base, &branch, before)?;

        let changes = capture(&mut self.git(&["status", "--porcelain"]))?;
        if changes.is_empty() {
            step("no changes; nothing to open a PR for");
            self.save_reports();
            return Ok(());
        }
        println!("{changes}");

        step("cargo mutants (after)");
        let after = match self.mutants("after")? {
            Some(c) => c,
            None => {
                step("the tests failed with no mutation; running them again");
                self.mutants("after")?.context(
                    "the tests fail before any mutation (after), twice: Claude's changes broke them",
                )?
            }
        };
        println!("before: {}\nafter:  {}", before.line(), after.line());

        if self.scope.no_pr {
            step("--no-pr: stopping before the commit");
            self.save_reports();
            return Ok(());
        }
        step("pull request");
        let body = self.pr_body(&base, before, after);
        let body_file = self.reports.join("pr.md");
        fs::write(&body_file, body)?;
        check(&mut self.git(&["add", "--all"]))?;
        let scope = self.scope.describe();
        let suffix = if scope.is_empty() {
            String::new()
        } else {
            format!(" ({scope})")
        };
        let msg = format!(
            "test: tighten tests against cargo-mutants{suffix}\n\nMissed mutants: {} -> {} (caught {} -> {}).",
            before.missed, after.missed, before.caught, after.caught
        );
        check(&mut self.git(&["commit", "--quiet", "-m", &msg]))?;
        check(&mut self.git(&["push", "--quiet", "-u", "origin", &branch]))?;
        let title = format!("Tighten tests against cargo-mutants{suffix}");
        let mut pr = Command::new("gh");
        pr.current_dir(&self.work)
            .args([
                "pr", "create", "--repo", &self.repo, "--base", &base, "--head", &branch,
            ])
            .args(["--title", &title, "--body-file"])
            .arg(&body_file);
        // More survivors than before means a removed test was load-bearing.
        if after.missed > before.missed {
            pr.arg("--draft");
        }
        check(&mut pr)?;
        self.save_reports();
        Ok(())
    }

    fn runner(&self) -> &Runner {
        self.runner.as_ref().expect("runner started")
    }

    /// The repo's own toolchain, when its flake has a default dev shell.
    fn dev_shell(&self) -> Result<Vec<String>> {
        if !self.work.join("flake.nix").exists() {
            return Ok(Vec::new());
        }
        let system = format!(
            "{}-{}",
            std::env::consts::ARCH,
            std::env::consts::OS.replace("macos", "darwin")
        );
        let attr = format!(".#devShells.{system}");
        let out = Command::new("nix")
            .current_dir(&self.work)
            .env("NIX_CONFIG", &self.nix_config)
            .args(["eval", "--json", &attr, "--apply", "s: s ? default"])
            .output()
            .context("running nix")?;
        if out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true" {
            step("using the flake's default dev shell");
            let flake = self.work.display().to_string();
            return Ok(vec![
                "nix".into(),
                "develop".into(),
                flake,
                "--command".into(),
            ]);
        }
        Ok(Vec::new())
    }

    fn git(&self, args: &[&str]) -> Command {
        let mut c = Command::new("git");
        c.current_dir(&self.work).args(args);
        c
    }

    /// cargo-mutants arguments shared by both passes and Claude's checks.
    fn mutants_args(&self) -> Vec<String> {
        let mut a = self.profile.args.clone();
        a.extend(self.scope.package_args());
        // nextest when the repo is set up for it, unless its mutants.toml
        // already chooses.
        if self.krate.join(".config/nextest.toml").exists()
            && !self.krate.join(".cargo/mutants.toml").exists()
        {
            a.extend(["--test-tool".into(), "nextest".into()]);
        }
        a
    }

    /// One cargo-mutants pass. None when the unmutated tree fails its tests
    /// (exit 4).
    fn mutants(&self, label: &str) -> Result<Option<Counts>> {
        let out = format!(".mutq/{label}");
        let mut argv: Vec<String> = [
            "mutants", "--jobs", &self.jobs, "--output", &out, "--colors", "never",
        ]
        .map(String::from)
        .to_vec();
        argv.extend(self.mutants_args());
        if let Some((k, n)) = self.scope.shard {
            argv.extend(["--shard".into(), format!("{k}/{n}")]);
        }
        argv.extend(test_args(self.uses_nextest(), &self.skip));
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let status = self
            .runner()
            .cargo(&self.krate, &argv)
            .status()
            .context("running cargo mutants")?;
        // 0 all caught, 2 some missed, 3 some timed out; 4 the unmutated tree
        // already fails its tests.
        match status.code() {
            Some(0 | 2 | 3) => {}
            Some(4) => return Ok(None),
            _ => bail!("cargo mutants ({label}) failed: {status}"),
        }
        let dir = self.krate.join(&out).join("mutants.out");
        let lines = |f: &str| {
            fs::read_to_string(dir.join(f))
                .map_or(0, |s| s.lines().filter(|l| !l.is_empty()).count())
        };
        Ok(Some(Counts {
            caught: lines("caught.txt"),
            missed: lines("missed.txt"),
            timeout: lines("timeout.txt"),
            unviable: lines("unviable.txt"),
        }))
    }

    /// The first pass. A failing baseline runs again, to tell a flaky or
    /// load-sensitive test from a broken one. Tests that fail twice are left
    /// out of this job; a run that stopped at its first failures may hide
    /// more, so that repeats while each round names new ones.
    fn before(&mut self) -> Result<Counts> {
        if let Some(c) = self.mutants("before")? {
            return Ok(c);
        }
        step(&format!(
            "the tests failed with no mutation ({}); running them again",
            names(&self.baseline_failures("before"))
        ));
        loop {
            if let Some(c) = self.mutants("before")? {
                if self.skip.is_empty() {
                    println!("they passed the second time: flaky, not broken");
                }
                return Ok(c);
            }
            let new: Vec<String> = self
                .baseline_failures("before")
                .into_iter()
                .filter(|t| !self.skip.contains(t))
                .collect();
            if new.is_empty() {
                bail!(
                    "the tests fail before any mutation and the log names no new failing test{}; fix them first",
                    if self.skip.is_empty() {
                        String::new()
                    } else {
                        format!(" (left out: {})", names(&self.skip))
                    }
                );
            }
            self.skip.extend(new);
            if self.skip.len() > MAX_SKIPPED {
                bail!(
                    "{} tests fail before any mutation ({}); fix them first",
                    self.skip.len(),
                    names(&self.skip)
                );
            }
            step(&format!(
                "leaving out test(s) that fail twice with no mutation: {}",
                names(&self.skip)
            ));
        }
    }

    /// The tests a failed baseline names, from cargo-mutants' log.
    fn baseline_failures(&self, label: &str) -> Vec<String> {
        let log = self
            .krate
            .join(".mutq")
            .join(label)
            .join("mutants.out/log/baseline.log");
        failing_tests(&fs::read_to_string(log).unwrap_or_default())
    }

    /// Whether cargo-mutants runs nextest for this job (by mutq's choice, the
    /// profile's args or the repo's mutants.toml).
    fn uses_nextest(&self) -> bool {
        let args = self.mutants_args();
        args.windows(2)
            .any(|w| w[0] == "--test-tool" && w[1] == "nextest")
            || args.iter().any(|a| a == "--test-tool=nextest")
            || fs::read_to_string(self.krate.join(".cargo/mutants.toml")).is_ok_and(|s| {
                s.lines().any(|l| {
                    let l = l.replace(' ', "");
                    l.starts_with("test_tool=") && l.contains("nextest")
                })
            })
    }

    fn claude(&self, base: &str, branch: &str, before: Counts) -> Result<()> {
        let scope = match self.scope.describe() {
            s if s.is_empty() => "the whole workspace".to_owned(),
            s => s,
        };
        let mut extra = self.mutants_args().join(" ");
        if !extra.is_empty() {
            extra.insert(0, ' ');
        }
        let place = if self.krate == self.work {
            "the repository root".to_owned()
        } else {
            format!(
                "`{}` (the workspace root, inside the repository)",
                self.krate.display()
            )
        };
        let mut cargo_note = if self.runner().in_container() {
            "`cargo` runs inside the project's build container (same paths, offline: \
             only already-fetched crates are available)."
                .to_owned()
        } else {
            "`cargo` runs on the host.".to_owned()
        };
        if !self.skip.is_empty() {
            cargo_note.push_str(&format!(
                " These tests fail on {base} with no mutation and are left out of this job \
                 (cargo-mutants runs without them): {}. Do not try to fix them.",
                names(&self.skip)
            ));
        }
        let test_tail: String = test_args(self.uses_nextest(), &self.skip)
            .iter()
            .map(|a| format!(" {}", sh_quote(a)))
            .collect();
        let prompt = PROMPT
            .replace("{repo}", &self.repo)
            .replace("{base}", base)
            .replace("{branch}", branch)
            .replace("{scope}", &scope)
            .replace("{place}", &place)
            .replace("{cargo_note}", &cargo_note)
            .replace("{test_args}", &test_tail)
            .replace("{mutants_args}", &extra)
            .replace("{jobs}", &self.jobs)
            .replace("{caught}", &before.caught.to_string())
            .replace("{missed}", &before.missed.to_string())
            .replace("{timeout}", &before.timeout.to_string())
            .replace("{unviable}", &before.unviable.to_string());
        let claude = std::env::var("MUTQ_CLAUDE").unwrap_or_else(|_| "claude".into());
        let work = self.work.to_str().context("non-UTF-8 work path")?;
        let mut argv = vec![
            claude.as_str(),
            "-p",
            "--permission-mode",
            "acceptEdits",
            "--output-format",
            "text",
        ];
        // Claude starts in the workspace; the rest of the repo stays editable.
        if self.krate != self.work {
            argv.extend(["--add-dir", work]);
        }
        argv.push("--allowedTools");
        argv.extend(ALLOWED_TOOLS);
        let mut child = self
            .runner()
            .host(&self.krate, &argv)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .context("starting claude")?;
        // The prompt goes in on stdin: --allowedTools takes every word after it.
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().context("claude stdin")?;
            stdin.write_all(prompt.as_bytes())?;
        }
        let status = child.wait()?;
        if !status.success() {
            bail!("claude exited with {status}");
        }
        Ok(())
    }

    fn pr_body(&self, base: &str, before: Counts, after: Counts) -> String {
        let summary = fs::read_to_string(self.krate.join(".mutq/summary.md"))
            .unwrap_or_else(|_| "_Claude wrote no summary; see the diff._".into());
        let missed = fs::read_to_string(self.krate.join(".mutq/after/mutants.out/missed.txt"))
            .unwrap_or_default();
        let mut missed_lines: Vec<&str> = missed.lines().collect();
        let more = missed_lines.len().saturating_sub(200);
        missed_lines.truncate(200);
        let scope = match self.scope.describe() {
            s if s.is_empty() => String::new(),
            s => format!(" ({s})"),
        };
        let row = |n: &str, b: usize, a: usize| format!("| {n} | {b} | {a} |\n");
        let mut s = format!(
            "A [cargo-mutants](https://mutants.rs) pass over `{base}`{scope}: tests added or \
             strengthened where a mutant survived, tests that catch nothing removed where safe.\n\n\
             | | before | after |\n|---|---:|---:|\n"
        );
        s += &row("caught", before.caught, after.caught);
        s += &row("missed", before.missed, after.missed);
        s += &row("timeout", before.timeout, after.timeout);
        s += &row("unviable", before.unviable, after.unviable);
        if after.missed > before.missed {
            s += "\n**More mutants survive than before**, so this is a draft: a removed test \
                  was catching something.\n";
        }
        if !self.skip.is_empty() {
            s += &format!(
                "\n**Left out:** {} failed on `{base}` with no mutation, twice, so this pass \
                 ran without {}: `{}`.\n",
                if self.skip.len() == 1 {
                    "this test"
                } else {
                    "these tests"
                },
                if self.skip.len() == 1 { "it" } else { "them" },
                self.skip.join("`, `")
            );
        }
        s += "\n";
        s += summary.trim();
        s += "\n";
        if !missed_lines.is_empty() {
            s += "\n<details><summary>Mutants still missed</summary>\n\n```\n";
            s += &missed_lines.join("\n");
            if more > 0 {
                s += &format!("\n... and {more} more");
            }
            s += "\n```\n</details>\n";
        }
        s
    }

    /// Keep the small text reports; the work tree is too big to keep around.
    fn save_reports(&self) {
        let mutq = self.krate.join(".mutq");
        let _ = fs::copy(mutq.join("summary.md"), self.reports.join("summary.md"));
        for label in ["before", "after"] {
            let from = mutq.join(label).join("mutants.out");
            let to = self.reports.join(label);
            for f in [
                "caught.txt",
                "missed.txt",
                "timeout.txt",
                "unviable.txt",
                "outcomes.json",
            ] {
                if from.join(f).exists() {
                    let _ = fs::create_dir_all(&to);
                    let _ = fs::copy(from.join(f), to.join(f));
                }
            }
        }
    }
}

impl Counts {
    fn line(&self) -> String {
        format!(
            "{} caught, {} missed, {} timeout, {} unviable",
            self.caught, self.missed, self.timeout, self.unviable
        )
    }
}

fn step(msg: &str) {
    println!("\n==> {msg}");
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

/// Arguments after cargo-mutants' `--`, for the test tool: leave `skip` out
/// (exact names).
fn test_args(nextest: bool, skip: &[String]) -> Vec<String> {
    if skip.is_empty() {
        return Vec::new();
    }
    let mut v = vec!["--".to_owned()];
    if nextest {
        let tests: Vec<String> = skip.iter().map(|t| format!("test(={t})")).collect();
        v.extend(["-E".to_owned(), format!("not ({})", tests.join(" | "))]);
    } else {
        v.extend(["--".to_owned(), "--exact".to_owned()]);
        for t in skip {
            v.extend(["--skip".to_owned(), t.clone()]);
        }
    }
    v
}

/// Tests a test run reports as failed: nextest's FAIL/TIMEOUT/SIG* lines
/// (`TIMEOUT [ 120.0s] (407/543) crate path::to::test`) and libtest's
/// `test path::to::test ... FAILED`. In order, each once.
fn failing_tests(log: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in log.lines() {
        let l = line.trim();
        let name = if let Some(rest) = l.strip_prefix("test ") {
            rest.strip_suffix(" ... FAILED").map(str::to_owned)
        } else {
            let l = match l.strip_prefix("TRY ") {
                Some(r) => r.split_once(' ').map_or("", |(_, r)| r),
                None => l,
            };
            let status = l.split_whitespace().next().unwrap_or("");
            let failed = matches!(status, "FAIL" | "TIMEOUT" | "ABORT" | "LEAK-FAIL")
                || status.starts_with("SIG");
            match (failed, l.split_once(']')) {
                (true, Some((_, rest))) => {
                    let rest = rest.trim_start();
                    let rest = match rest.strip_prefix('(') {
                        Some(r) => r.split_once(')').map_or("", |(_, r)| r),
                        None => rest,
                    };
                    let words: Vec<&str> = rest.split_whitespace().collect();
                    (words.len() == 2).then(|| words[1].to_owned())
                }
                _ => None,
            }
        };
        if let Some(n) = name
            && !n.is_empty()
            && !out.contains(&n)
        {
            out.push(n);
        }
    }
    out
}

fn names(tests: &[String]) -> String {
    if tests.is_empty() {
        "no test named".to_owned()
    } else {
        tests.join(", ")
    }
}

/// A word for a shell command line in the prompt.
fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_=.:/,".contains(c))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn capture(c: &mut Command) -> Result<String> {
    let out = c
        .output()
        .with_context(|| format!("running {:?}", c.get_program()))?;
    if !out.status.success() {
        bail!(
            "{:?} failed: {}",
            c.get_program(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nextest_and_libtest_failures() {
        let log = "\
     TIMEOUT [ 120.008s] (407/543) lectica ui::language_tests::no_language_cuts_text
        PASS [   0.010s] (408/543) lectica ui::ok
        FAIL [   0.004s] studica-core::tests diff::moves
  TRY 2 FAIL [   0.004s] studica-core::tests diff::moves
      SIGSEGV [   1.0s] lectica::bin/lectica crash
     TIMEOUT [ 120.008s] (407/543) lectica ui::language_tests::no_language_cuts_text
test parse::rejects_garbage ... FAILED
test parse::accepts ... ok
     Summary [ 210.461s] 409/596 tests run: 407 passed (18 slow), 2 timed out, 0 skipped
";
        assert_eq!(
            failing_tests(log),
            [
                "ui::language_tests::no_language_cuts_text",
                "diff::moves",
                "crash",
                "parse::rejects_garbage"
            ]
        );
        assert!(failing_tests("test result: ok. 3 passed").is_empty());
    }

    #[test]
    fn test_args_per_tool() {
        assert!(test_args(true, &[]).is_empty());
        let skip = ["a::b".to_owned(), "c".to_owned()];
        assert_eq!(
            test_args(true, &skip),
            ["--", "-E", "not (test(=a::b) | test(=c))"]
        );
        assert_eq!(
            test_args(false, &skip),
            ["--", "--", "--exact", "--skip", "a::b", "--skip", "c"]
        );
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("--skip"), "--skip");
        assert_eq!(sh_quote("not (test(=a))"), "'not (test(=a))'");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
    }
}
