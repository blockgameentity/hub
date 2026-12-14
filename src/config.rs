//! Which machines exist and what each one does: the JSON in $HUB_CONFIG,
//! written per host by the NixOS config (home/hub.nix).

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// This machine's node name.
    #[serde(rename = "self")]
    pub me: String,
    /// The node that keeps the queue (pueue) and answers for the others.
    pub hub: String,
    pub nodes: BTreeMap<String, Node>,
    /// Where the shared services are, on the tailnet.
    #[serde(default)]
    pub services: Services,
    /// What this machine has that hub's root commands need (join, trusted-boot).
    #[serde(default)]
    pub host: Host,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Services {
    /// `hub serve` on the hub, e.g. `http://desu.example.ts.net:7480`: wake
    /// and the shared clipboard, without a Tailscale SSH login.
    #[serde(default)]
    pub serve: Option<String>,
    /// ntfy's tailnet entrance (publishing needs no token there), e.g.
    /// `http://desu.example.ts.net:2586`.
    #[serde(default)]
    pub notify: Option<String>,
    /// The flake every machine is built from, for machines without a clone.
    #[serde(default)]
    pub flake: Option<String>,
    /// The local clone of it (`/etc/nixos`).
    #[serde(default)]
    pub flake_dir: Option<String>,
    /// The binary cache's tailnet host (the netrc `machine`).
    #[serde(default)]
    pub cache: Option<String>,
    /// The sccache-dist scheduler, e.g. `http://desu.example.ts.net:10600`.
    #[serde(default)]
    pub build_scheduler: Option<String>,
    /// The container registry's push address on the tailnet
    /// (`desu.example.ts.net:5000`); `hub join` logs podman in there.
    #[serde(default)]
    pub registry: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    /// Secure Boot + TPM2 unlock (`hub trusted-boot`).
    #[serde(default)]
    pub trusted_boot: Option<TrustedBoot>,
    /// Uploads to the private binary cache (`hub join` fetches its token).
    #[serde(default)]
    pub cache_client: bool,
    /// Runs an sccache-dist build server (`hub join` fetches its token).
    #[serde(default)]
    pub build_server: bool,
    /// Can send Nix builds to the other machines (`hub join` fetches the SSH key).
    #[serde(default)]
    pub nix_builder: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedBoot {
    /// The LUKS device sealed to the TPM.
    pub device: String,
    #[serde(default)]
    pub pin: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    /// SSH destination (Tailscale SSH), e.g. `desu@desu`.
    pub ssh: String,
    /// What it is, for `hub nodes`: server, worker, desktop, laptop, mac...
    #[serde(default)]
    pub kind: String,
    /// Runs queue jobs: the hub's pueue group that feeds it.
    #[serde(default)]
    pub queue: Option<QueueSlot>,
    /// Wake-on-LAN: the MAC address of its wired interface.
    #[serde(default)]
    pub mac: Option<String>,
    /// Broadcast address the magic packet goes to (default 255.255.255.255).
    #[serde(default)]
    pub broadcast: Option<String>,
    /// Suspends itself when idle (`hub idle`); the hub wakes it for work.
    #[serde(default)]
    pub sleeps: bool,
    /// Runs an sccache-dist build server: `hub build` wakes it (if it sleeps or has a `mac`).
    #[serde(default)]
    pub builds: bool,
    /// Builds Nix derivations for the other machines (ssh-ng, as
    /// `nix-ssh@hub-NAME`): `hub capacity` lists it in their builders file.
    #[serde(default)]
    pub nix_builder: bool,
    /// How much one of its CPU threads compiles, against the fastest
    /// machine's (1.0); measured once, with every thread busy.
    #[serde(default)]
    pub speed: Option<f64>,
    /// The share of its CPU threads the fleet's builds may fill (1.0: all of
    /// them; a server keeps some for its services).
    #[serde(default)]
    pub ceiling: Option<f64>,
    /// Its CPU threads: what it offers while asleep, before it has reported.
    #[serde(default)]
    pub threads: Option<u32>,
}

impl Node {
    pub fn speed(&self) -> f64 {
        self.speed.unwrap_or(1.0)
    }

    pub fn ceiling(&self) -> f64 {
        self.ceiling.unwrap_or(1.0).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueSlot {
    pub group: String,
    #[serde(default = "one")]
    pub parallel: u32,
}

fn one() -> u32 {
    1
}

impl Config {
    pub fn load() -> Result<Config> {
        match std::env::var_os("HUB_CONFIG") {
            Some(path) => {
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.to_string_lossy()))?;
                let c: Config = serde_json::from_str(&text)
                    .with_context(|| format!("parsing {}", path.to_string_lossy()))?;
                c.check()?;
                Ok(c)
            }
            None => Ok(Config::fallback()),
        }
    }

    /// No config: the mutq setup from before hub (one server, desu).
    fn fallback() -> Config {
        let hub = "desu".to_owned();
        let ssh = std::env::var("MUTQ_HOST").unwrap_or_else(|_| "desu@desu".into());
        let me = if std::env::var_os("MUTQ_LOCAL").is_some() {
            hub.clone()
        } else {
            "client".into()
        };
        let mut nodes = BTreeMap::new();
        nodes.insert(
            hub.clone(),
            Node {
                ssh,
                kind: "server".into(),
                queue: Some(QueueSlot {
                    group: "mutq".into(),
                    parallel: 1,
                }),
                ..Node::default()
            },
        );
        Config {
            me,
            hub,
            nodes,
            services: Services::default(),
            host: Host::default(),
        }
    }

    fn check(&self) -> Result<()> {
        let hub = self
            .nodes
            .get(&self.hub)
            .with_context(|| format!("hub {:?} is not among the nodes", self.hub))?;
        if hub.queue.is_none() {
            bail!("the hub ({}) needs a queue group", self.hub);
        }
        let mut groups: Vec<_> = self.queue_nodes().map(|(_, q)| &q.group).collect();
        groups.sort();
        groups.dedup();
        if groups.len() != self.queue_nodes().count() {
            bail!("two nodes share a queue group");
        }
        Ok(())
    }

    pub fn is_hub(&self) -> bool {
        self.me == self.hub
    }

    /// This machine's own entry, if it is one of the nodes.
    pub fn me_node(&self) -> Option<&Node> {
        self.nodes.get(&self.me)
    }

    pub fn hub_node(&self) -> &Node {
        &self.nodes[&self.hub]
    }

    /// Whether this machine runs queue jobs itself.
    pub fn runs_jobs(&self) -> bool {
        self.nodes.get(&self.me).is_some_and(|n| n.queue.is_some())
    }

    /// Nodes that run jobs, the hub first.
    pub fn queue_nodes(&self) -> impl Iterator<Item = (&str, &QueueSlot)> {
        let hub = std::iter::once(self.hub.as_str());
        let rest = self
            .nodes
            .keys()
            .map(String::as_str)
            .filter(|n| *n != self.hub);
        hub.chain(rest)
            .filter_map(|n| self.nodes[n].queue.as_ref().map(|q| (n, q)))
    }

    pub fn node_for_group(&self, group: &str) -> Option<&str> {
        self.queue_nodes()
            .find(|(_, q)| q.group == group)
            .map(|(n, _)| n)
    }

    pub fn node(&self, name: &str) -> Result<&Node> {
        self.nodes.get(name).with_context(|| {
            let known: Vec<_> = self.nodes.keys().map(String::as_str).collect();
            format!("no node {name:?} (known: {})", known.join(", "))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<Config> {
        let c: Config = serde_json::from_str(s)?;
        c.check()?;
        Ok(c)
    }

    const TWO: &str = r#"{
        "self": "desktop", "hub": "desu",
        "nodes": {
            "desu": { "ssh": "desu@desu", "queue": { "group": "mutq" } },
            "worker": { "ssh": "desu@worker", "queue": { "group": "mutq-worker" }, "sleeps": true, "mac": "aa:bb:cc:dd:ee:ff" },
            "desktop": { "ssh": "desu@desktop" }
        }
    }"#;

    #[test]
    fn queue_nodes_hub_first() {
        let c = parse(TWO).unwrap();
        let names: Vec<_> = c.queue_nodes().map(|(n, _)| n).collect();
        assert_eq!(names, ["desu", "worker"]);
        assert_eq!(c.node_for_group("mutq-worker"), Some("worker"));
        assert_eq!(c.node_for_group("default"), None);
        assert!(!c.is_hub());
        assert!(!c.runs_jobs());
        assert_eq!(c.queue_nodes().next().unwrap().1.parallel, 1);
    }

    #[test]
    fn rejects_bad_configs() {
        assert!(parse(r#"{"self":"a","hub":"x","nodes":{"a":{"ssh":"a"}}}"#).is_err());
        assert!(parse(r#"{"self":"a","hub":"a","nodes":{"a":{"ssh":"a"}}}"#).is_err());
        assert!(
            parse(
                r#"{"self":"a","hub":"a","nodes":{"a":{"ssh":"a","queue":{"group":"g"}},"b":{"ssh":"b","queue":{"group":"g"}}}}"#
            )
            .is_err()
        );
        assert!(
            parse(
                r#"{"self":"a","hub":"a","nodes":{"a":{"ssh":"a","queue":{"group":"g"},"typo":1}}}"#
            )
            .is_err()
        );
    }
}
