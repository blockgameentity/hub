//! Which machines exist and what each one does: the JSON in $HUB_CONFIG,
//! written per host by the NixOS config (home/hub.nix).

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// This machine's node name.
    #[serde(rename = "self")]
    pub me: String,
    /// The node that answers for the others.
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
    // Ignore retired queue metadata on machines awaiting a rebuild.
    #[serde(default, rename = "queue")]
    pub(crate) _legacy: Option<serde::de::IgnoredAny>,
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

    /// No config: single-server fallback (one server, desu).
    fn fallback() -> Config {
        let hub = "desu".to_owned();
        let ssh = std::env::var("HUB_HOST").unwrap_or_else(|_| "desu@desu".into());
        let me = if std::env::var_os("HUB_LOCAL").is_some() {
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
        self.nodes
            .get(&self.hub)
            .with_context(|| format!("hub {:?} is not among the nodes", self.hub))?;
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

    #[test]
    fn rejects_bad_configs() {
        assert!(parse(r#"{"self":"a","hub":"x","nodes":{"a":{"ssh":"a"}}}"#).is_err());
        assert!(parse(r#"{"self":"a","hub":"a","nodes":{"a":{"ssh":"a","typo":1}}}"#).is_err());
    }
}
