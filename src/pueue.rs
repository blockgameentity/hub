//! The hub's pueue, as data: what is queued and running where, and moving a
//! queued task to another group.

use std::collections::BTreeMap;
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct State {
    tasks: BTreeMap<String, Task>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Task {
    pub id: u32,
    pub command: String,
    pub path: String,
    #[serde(default)]
    pub envs: BTreeMap<String, String>,
    pub group: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub priority: i32,
    status: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Queued,
    Running,
    Other,
}

impl Task {
    pub fn status(&self) -> Status {
        // v4: {"Queued": {...}}, {"Running": {...}}, or a bare string.
        let kind = match &self.status {
            serde_json::Value::String(s) => s.as_str(),
            serde_json::Value::Object(m) => m.keys().next().map_or("", String::as_str),
            _ => "",
        };
        match kind {
            "Queued" => Status::Queued,
            "Running" | "Paused" => Status::Running,
            _ => Status::Other,
        }
    }

    /// Placed on its node by hand (`hub queue add --on`): balance leaves it.
    pub fn pinned(&self) -> bool {
        self.label.as_deref().is_some_and(|l| l.contains(" @"))
    }
}

pub fn tasks() -> Result<Vec<Task>> {
    let out = Command::new("pueue")
        .args(["status", "--json"])
        .output()
        .context("running pueue")?;
    if !out.status.success() {
        bail!(
            "pueue status: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    parse(&out.stdout)
}

fn parse(json: &[u8]) -> Result<Vec<Task>> {
    let state: State = serde_json::from_slice(json).context("parsing pueue status")?;
    Ok(state.tasks.into_values().collect())
}

/// Counts per group: (queued, running).
pub fn load(tasks: &[Task], group: &str) -> (usize, usize) {
    let of = |s| {
        tasks
            .iter()
            .filter(|t| t.group == group && t.status() == s)
            .count()
    };
    (of(Status::Queued), of(Status::Running))
}

/// Make sure the group exists; one that does keeps its settings.
pub fn ensure_group(group: &str, parallel: u32) {
    let _ = Command::new("pueue")
        .args(["group", "add", group, "--parallel", &parallel.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// `pueue add`, returning the new id. `envs` given: the task runs with exactly
/// that environment (a moved task keeps the one it was queued with).
pub fn add(
    group: &str,
    label: &str,
    priority: i32,
    dir: &str,
    command: &[String],
    envs: Option<&BTreeMap<String, String>>,
) -> Result<u32> {
    let mut c = Command::new("pueue");
    c.args(["add", "--print-task-id", "--group", group, "--label", label])
        .args(["--priority", &priority.to_string()])
        .args(["--working-directory", dir, "--"])
        .args(command);
    if let Some(envs) = envs {
        // pueue itself must still be found, and reach its daemon.
        let path = std::env::var("PATH").unwrap_or_default();
        c.env_clear().envs(envs);
        if !envs.contains_key("PATH") {
            c.env("PATH", path);
        }
    }
    let out = c.output().context("running pueue")?;
    if !out.status.success() {
        bail!(
            "pueue add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .context("pueue add printed no id")
}

/// Move a queued task to another group: the same command, label, priority,
/// directory and environment, under a new id. Returns that id.
pub fn move_to(task: &Task, group: &str) -> Result<u32> {
    let id = add(
        group,
        task.label.as_deref().unwrap_or(&task.command),
        task.priority,
        &task.path,
        std::slice::from_ref(&task.command),
        Some(&task.envs),
    )?;
    let removed = Command::new("pueue")
        .args(["remove", &task.id.to_string()])
        .stdout(Stdio::null())
        .status()
        .context("running pueue")?;
    if !removed.success() {
        // It started meanwhile: drop the copy instead.
        let _ = Command::new("pueue")
            .args(["remove", &id.to_string()])
            .status();
        bail!("task {} is no longer queued", task.id);
    }
    Ok(id)
}

pub fn run(args: &[&str]) -> Result<ExitCode> {
    let status = Command::new("pueue")
        .args(args)
        .status()
        .context("running pueue")?;
    Ok(crate::exit_code(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATE: &str = r#"{
      "tasks": {
        "1": {"id":1,"command":"mutq run a/b","path":"/home/desu","envs":{"PATH":"/bin"},"group":"mutq","label":"a/b","priority":0,
              "status":{"Running":{"enqueued_at":"x","start":"y"}}},
        "2": {"id":2,"command":"mutq run c/d","path":"/home/desu","envs":{},"group":"mutq","label":"c/d 0/2","priority":1,
              "status":{"Queued":{"enqueued_at":"x"}}},
        "3": {"id":3,"command":"mutq run e/f","path":"/home/desu","envs":{},"group":"mutq-worker","label":"e/f @worker","priority":0,
              "status":{"Done":{"enqueued_at":"x","start":"y","end":"z","result":"Success"}}},
        "4": {"id":4,"command":"true","path":"/","envs":{},"group":"default","label":null,"priority":0,"status":"Queued"}
      },
      "groups": {"mutq": {"status":"Running","parallel_tasks":1}}
    }"#;

    #[test]
    fn parses_v4_status() {
        let t = parse(STATE.as_bytes()).unwrap();
        assert_eq!(t.len(), 4);
        assert_eq!(load(&t, "mutq"), (1, 1));
        assert_eq!(load(&t, "mutq-worker"), (0, 0));
        assert_eq!(load(&t, "default"), (1, 0));
        let pinned: Vec<_> = t.iter().filter(|t| t.pinned()).map(|t| t.id).collect();
        assert_eq!(pinned, [3]);
    }
}
