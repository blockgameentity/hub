//! Per-repository settings, from the JSON list home/mutq.nix writes
//! (`desu.mutq.profiles`, path in MUTQ_PROFILES). The first profile whose
//! `repos` matches is used; a repo without one runs on the host as is.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Deserialize, Default, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    /// `Owner/repo` or `Owner/*`, compared case-insensitively.
    pub repos: Vec<String>,
    /// Workspace (or crate) directory inside the repo, when not its root.
    pub dir: Option<String>,
    /// Extra `cargo mutants` arguments, for both passes.
    pub args: Vec<String>,
    /// Environment for cargo. `{name}` is replaced with the host port of
    /// service `name`.
    pub env: BTreeMap<String, String>,
    /// Run cargo (and cargo-mutants) in this container instead of on the host.
    pub container: Option<Container>,
    /// Throwaway containers started for the job and removed after it.
    pub services: BTreeMap<String, Service>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Container {
    /// Image name. With `containerfile`, mutq builds it when missing and tags
    /// it with the file's store hash, so a changed file means a new image.
    pub image: String,
    pub containerfile: Option<PathBuf>,
    /// CARGO_HOME in the image; its registry and git caches are kept between
    /// jobs in ~/mutq/cargo.
    #[serde(default = "default_cargo_home")]
    pub cargo_home: String,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub image: String,
    /// Port inside the container; published on a free 127.0.0.1 port.
    pub port: u16,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Command run in the container until it succeeds (up to 2 minutes);
    /// without one, mutq waits for the port to accept connections.
    #[serde(default)]
    pub ready: Vec<String>,
    /// User to run `ready` as. RabbitMQ needs its own: run as root, the probe
    /// writes the Erlang cookie first and the server can then not read it.
    #[serde(default)]
    pub ready_user: Option<String>,
}

fn default_cargo_home() -> String {
    "/usr/local/cargo".into()
}

impl Profile {
    pub fn find(repo: &str) -> Result<Profile> {
        let Some(path) = std::env::var_os("MUTQ_PROFILES") else {
            return Ok(Profile::default());
        };
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", PathBuf::from(&path).display()))?;
        let all: Vec<Profile> = serde_json::from_str(&text).context("parsing MUTQ_PROFILES")?;
        Ok(all
            .into_iter()
            .find(|p| p.repos.iter().any(|pat| matches(pat, repo)))
            .unwrap_or_default())
    }
}

fn matches(pattern: &str, repo: &str) -> bool {
    let (pattern, repo) = (pattern.to_ascii_lowercase(), repo.to_ascii_lowercase());
    match pattern.strip_suffix("/*") {
        Some(owner) => repo.split_once('/').is_some_and(|(o, _)| o == owner),
        None => pattern == repo,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_patterns() {
        assert!(matches("ExamWatcher/*", "examwatcher/api"));
        assert!(matches("ExamWatcher/api", "examwatcher/API"));
        assert!(!matches("ExamWatcher/api", "ExamWatcher/desktop"));
        assert!(!matches("ExamWatcher/*", "other/api"));
        assert!(!matches("Exam/*", "ExamWatcher/api"));
    }

    #[test]
    fn parses_a_full_profile() {
        let json = r#"[{"repos":["o/*"],"dir":"sub","args":["--workspace"],
            "env":{"DATABASE_URL":"postgres://127.0.0.1:{pg}/x"},
            "container":{"image":"img","containerfile":"/nix/store/abc-Containerfile"},
            "services":{"pg":{"image":"postgres","port":5432,"ready":["pg_isready"]}}}]"#;
        let all: Vec<Profile> = serde_json::from_str(json).unwrap();
        let p = &all[0];
        assert_eq!(p.dir.as_deref(), Some("sub"));
        let c = p.container.as_ref().unwrap();
        assert_eq!(c.cargo_home, "/usr/local/cargo");
        assert_eq!(p.services["pg"].port, 5432);
        assert!(serde_json::from_str::<Vec<Profile>>(r#"[{"repo":["x"]}]"#).is_err());
    }
}
