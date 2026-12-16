# hub

One command for all of my machines: a server (the hub), a worker that sleeps
until there is work, two workstations and a Mac, over Tailscale. The same
binary runs everywhere; each machine's `$HUB_CONFIG` (written by
[nixos-config](https://github.com/blockgameentity/nixos-config), `home/hub.nix`)
says which machine it is and what the others do. Anything that needs the hub's
state is forwarded to it over Tailscale SSH.

| Command | |
| --- | --- |
| `hub nodes` | Every machine: up, asleep or off. |
| `hub wake NODE` | Wake-on-LAN from the hub, then wait until it answers. |
| `hub idle` | On a worker, from a timer: suspend after 30 idle minutes. |
| `hub cloud tier` / `status` | On the hub, nightly: old files from full local disks move to the encrypted cloud drives (rclone), keeping their paths in the pool. |
| `hub deploy [NODE]` | Put the pushed nixos-config commit on a machine: it builds there, asks for sudo once, switches in a transient unit, and switches back by itself if the machine falls off the tailnet. `--push`, `--boot`, `--rollback`. |
| `hub build [ARGS]` | `cargo build ARGS` with every machine's cores (sccache-dist; build servers that are asleep or off are woken over Wake-on-LAN). `--cmd test`, `--status`. |
| `hub capacity` | Every machine's free CPU threads for builds, as the hub has them. `daemon` (on every machine, a service) measures, reports and keeps the build files current; `machines` prints the Nix builders file this machine would use. |
| `hub logs NODE` | That machine's journal, collected on the hub (readable while it is off). `-f`, `-u UNIT`, `-b`, `-p err`, `-g TEXT`. |
| `hub clip copy` / `paste` / `show` | One clipboard for all machines (`-` for stdin/stdout). |
| `hub send FILE... [--to NODE]` | Taildrop to a machine; with no `--to`, a link on i.desu.re. |
| `hub notify MESSAGE` | A push notification (ntfy). `-t TITLE`, `-p 1..5`, `--topic`. |
| `hub join` | Once per machine: its secrets from the hub (cache and build tokens, the shell-history login). |
| `hub trusted-boot` | Secure Boot with our own keys, then TPM2 unlock; run once per step. |
| `hub serve` | On the hub: the tailnet daemon behind `wake`, `clip` and `capacity`, so they need no SSH login. |


## Over the tailnet, without SSH

`hub serve` on the hub answers `POST /wake/NODE` and `GET`/`PUT /clip` on
the tailnet only. Hotkeys and root services use it, so they never hit
Tailscale SSH's browser check. Notifications go to ntfy's tailnet entrance,
which adds the publishing token itself.

Every build machine's `hub capacity daemon` also reports its free threads
there (`PUT /capacity/NODE`, every 15 s); `GET /capacity` hands out all of
them with their age.

## How builds spread

Each machine measures what it can give below its ceiling (the share of its
threads the fleet may fill), twice: Nix builds come first, so idle-priority
work (niced: sccache-dist) counts as free for them; `hub build`'s
compiles take what nothing else wants, so everything but themselves counts
as busy. Load that takes room away counts within seconds; room comes back
over about a minute. The sccache-dist build server offers the scheduler its
share at every heartbeat (a file; nixos-config patches sccache for that),
and machines that send Nix builds away rewrite their builders file every
30 s: a builder gets one job slot per 4 free threads and a speed factor of
free threads × its `speed`, and `big-parallel` builds only if it can give at
least half of what the sending machine has. A builder with less than one
free thread drops out; a sleeping one is listed (and woken) only where
`--wake-sleepers` says so.

Mutation testing is now handled by [Desmonika](https://github.com/blockgameentity/desmonika).

## Build

```
nix build github:blockgameentity/hub
```

Also in [blockgameentity/pkgs](https://github.com/blockgameentity/pkgs) (the
binary cache at https://nix.desu.re).
