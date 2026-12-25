<div align="center">

<img src="docs/branding/skytender-mark.svg" alt="" width="88">

# Skytender

**Centrally managed restic backups for macOS and Linux on your LAN.**<br>
Agents back up to the cloud on their own – pCloud, Internxt and kDrive via rclone.<br>
Scheduling and monitoring happen in a web UI: What? When? Where to?

[![macOS](https://img.shields.io/badge/macOS-arm64%20%7C%20x86__64-000000?logo=apple&logoColor=white)](#prerequisites)
[![Linux](https://img.shields.io/badge/Linux-Debian%20%7C%20Ubuntu%20%7C%20Arch-FCC624?logo=linux&logoColor=black)](#prerequisites)
[![Rust](https://img.shields.io/badge/Rust-2024-CE422B?logo=rust&logoColor=white)](https://www.rust-lang.org)
[![restic](https://img.shields.io/badge/restic-%E2%89%A5%200.17-2F6DB5)](https://restic.net)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

[Features](#features) ·
[Architecture](#architecture) ·
[Installation](#installation) ·
[Command line](#command-line) ·
[Data](#data) ·
[Security](#security) ·
[Development](#development)

<br>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dashboard-dark.png">
  <img src="docs/screenshots/dashboard.png" alt="Skytender dashboard with four nodes, an alert in the node inspector, a live transfer and one agent awaiting approval" width="900">
</picture>

</div>

---

## Why Skytender?

restic is an excellent backup tool, but with ten machines you end up with ten cron jobs,
ten password files, and nobody notices when one of them has been failing for weeks.
Skytender puts a small agent on every machine and a server with a web UI alongside them.
The server schedules and monitors; the agents back up on their own, even when the server
is down or the laptop is on the road.

- 🤖 **Autonomous agents:** The schedule, the restic invocation and the job history live on the Node. Backups keep running when the server goes down.
- 📡 **Finds itself:** Agents announce themselves on the LAN via mDNS and are paired with an 8-digit code – no IP addresses or config files required.
- 🗓️ **What, when, where to:** You manage Sources, Targets, Plans and the rclone configuration centrally in the web UI. Servers and VMs back up on a cron schedule, laptops "at least every 24 h", only on AC power and throttled.
- 🧹 **Maintenance included:** Pruning according to retention rules, repo checks, data spot checks; with email alerts whenever something fails or is overdue.
- 🗂️ **One-click Restore:** Browse Snapshots, pick files or folders, and restore them to a folder of your choice or to their original location.
- 🔁 **Migration and standby:** A second server replicates the database and takes over at the push of a button. A returning old server is turned away, and no agent has to be paired again.
- 🧰 **Emergency kit:** All repo passwords and rclone configurations in one encrypted file. With it you can get at every backup, even without Skytender.
- 🦀 **A single binary:** written in Rust; agent, server and web UI all ship in one program. Packages are available for Debian/Ubuntu, Arch and macOS.

## Features

### Agent

- Two kinds of schedules:
  - **Cron** in local time. Missed runs are caught up **once** after power-on, not several times.
  - **Opportunistic** ("at least every 24 h, between 08:00 and 23:00") for laptops.
- Laptop conditions: AC power only, minimum battery level, delay after wake. While a job runs, the agent keeps the Mac awake; on battery it still sleeps when the lid is closed.
- Bandwidth rules per Plan and time of day, one restic run per repo, failed runs are retried.
- A running backup can be stopped (web UI or `skytender agent cancel`). The agent then removes the data that backup had uploaded from the Target, so nothing is left behind; a stopped run is not retried, the Plan waits for its next regular run.
- restic reaches rclone through a private Unix socket (`rclone serve restic`), which is several times faster than a pipe for some cloud backends (filen).
- The agent creates repos itself on the first run, including a random password (file mode 0600). It cleans up stale locks and removes a local restic cache left broken by a crash (restic rebuilds it from the repo).
- Live view of running jobs: progress, current and average upload speed in Mbit/s, and the current step when backups are deleted or pruned, or a cancelled run's upload is removed.
- Job history with amount of data uploaded, throughput in Mbit/s and retries. This lets you spot unreliable cloud Targets.
- Can also run entirely without a server (Targets, Sources and Plans in `agent.toml`).

### Server and web UI

- **Dashboard:** see which Nodes are online, how many Plans are healthy, how much data was uploaded in the last 24 h and which Plan has gone longest without a successful backup. Filter Nodes by name, address or operating system and compare their last 14 runs.
  - Select a row to inspect that Node’s alerts, enabled Plans, last successes and configuration. Click its name to open the Node page. The filter and selection survive automatic refreshes.
  - Running jobs show their progress. For backups reporting upload speeds, the graph shows the last 30 minutes at most. It starts with the second measurement. The server samples at its normal poll interval and keeps these readings in memory only.
- **Node page:**
  - Plans with last success, next run and blockers ("On battery", "Wake delay, 3 min left"); schedules read as plain English ("daily at 04:00", "every 4 days"), with the cron expression on hover
  - "Back up now", and "Stop" on a running job: a stopped backup removes the data it had uploaded from the Target
  - Deleting a plan keeps its backups, or deletes them too: the dialog first shows how many snapshots there are, from when, how much space they free, what else is in the repository (including snapshots left over from plans that no longer exist, which it can delete as well) and whether another Target has a copy, and then asks for the admin password
  - A ready-made `restic ls` command per plan (repository, rclone config and password, password masked until asked for) to work with the repo by hand on the Node
  - Maintenance & Snapshots (collapsible) with the Snapshot browser; loading a Snapshot shows a progress card with a Cancel button
  - Backups left over from deleted or renamed plans are listed with the Target's Snapshots, where they can be deleted, or taken over by creating the plan again
  - Recent runs with filters (problems/OK, plan, trigger, period), a search for run number, snapshot ID or error text, and paging. Successful backups that found no changes are hidden unless asked for, a hint points to runs with problems in the last 7 days, and a click on a plan name filters by it, a click on a snapshot ID opens it. The filter is part of the address, so it survives a reload and can be bookmarked
  - Error messages expandable via an arrow
  - Events in a column of their own (next to plans and runs on wide screens, collapsible), without run starts and ends unless asked for, with "Load older"
  - Run history is cleaned up after a configurable time (Settings, default 180 days); failed runs and each plan's newest run are kept
- **Targets page:** the restic repository each Node gets on a Target (e.g. `rclone:internxt:restic/<node ID>`) and the maintenance schedules in plain English.
- **Forms** for Targets, Sources and Plans. Cron fields explain themselves while you type, and the Target form picks the rclone remote from a dropdown and previews the repository. Invalid input such as a malformed cron expression never reaches the Node.
- **Central rclone.conf:** upload it under "Targets" (file or text) and view it with tokens and passwords hidden. The server stores it encrypted and distributes it to all Nodes; the page shows which remotes the Targets use and which Node has the current version. For OAuth tokens with a refresh token (kDrive), the server renews them itself and distributes only the valid access token – all Nodes share one token without locking each other out.
- **Existing configuration is preserved:** When pairing, the server adopts the Plans already configured locally on an agent.
- **Look and feel:** light and dark theme (switch in the sidebar; without a choice it follows the system), relative times with the exact time on hover, confirmation dialogs that say what happens to the data, and toasts for results.

<table>
  <tr>
    <td width="50%"><img src="docs/screenshots/node.png" alt="Node page with a running backup, Plans, maintenance tasks and recent runs"></td>
    <td width="50%"><img src="docs/screenshots/target.png" alt="Target form with the maintenance schedules explained in plain language"></td>
  </tr>
  <tr>
    <td align="center"><sub>Node page: running backup, Plans, maintenance, recent runs</sub></td>
    <td align="center"><sub>Target with its maintenance schedules</sub></td>
  </tr>
</table>

### Maintenance and Restore

| Task | Default | restic |
|---|---|---|
| Prune | Sundays 05:00 | `forget` per Plan with its retention (7/4/12/3), then `prune` |
| Check | Wednesdays 06:00 | `check` |
| Data check | 1st of the month 07:00 | `check --read-data-subset=5%` |

<p align="center"><img src="docs/screenshots/restore.png" alt="Snapshot browser: select files and folders and choose where to restore them" width="760"></p>

By default, Restore writes to a new folder under `/var/tmp/skytender-restore`, so nothing gets overwritten. Alternatively you can restore to a directory of your choice (a new folder gets the owner and permissions of the folder it is in) or to the original location. For existing files there are four modes: never, if newer, if changed, always overwrite.

### Migration, standby and emergency kit

- **Fleet bundle:** CA and database in one password-protected file. Use it to move the server or set up a standby.
- **Standby:** It replicates every 5 minutes, reports an outage of the active server and becomes active through **promotion**. From then on the agents only accept configuration from the new "epoch". A returning old server demotes itself, so there is no split brain.
- **Without a database:** A server with nothing but the CA rebuilds all Targets, Sources and Plans from the agents.
- **Emergency kit:** Repo passwords and rclone configurations of all Nodes, encrypted. `skytender kit open` displays them even without a server, along with instructions for plain restic.
- **Mail from the agent:** If an agent can't reach an active server for a long time and its backups fail, it reports in by email itself.

All of this lives on the **Settings** page: the server's role (with "Promote" on a standby), the emergency kit with the Nodes whose repo passwords it contains, the fleet bundle with instructions for moving the server or setting up a standby, the SMTP settings with a test email, the server's identity (ID, fleet CA, epoch, data directory) and the alert history.

<details>
<summary>Screenshot of the Settings page</summary>
<br>
<p align="center"><img src="docs/screenshots/settings.png" alt="Settings page: server role, emergency kit, fleet bundle, email alerts, server identity and alert history" width="760"></p>
</details>

### Alerts (email)

| Alert | Condition |
|---|---|
| Backup failed | 2 failures in a row |
| Backup overdue | no success by half an interval after a missed cron slot, or for 3 × "at least every …" (longer if the time window is closed); not while the Node is offline, and only after 3 h online once it is back |
| Clean-up failed | 2 failures in a row |
| Check failed | immediately, with restic's repair hint |
| Deleting backups failed | when the agent has given up after its retries |
| rclone remote missing | the remote of a Target in use is not set up on the Node (neither centrally nor locally) |
| rclone token not renewed | the server can't renew the OAuth token of a remote in the central rclone.conf |
| Configuration rejected | a Node refuses the configuration the server pushes |
| Node unreachable | for more than 168 h (configurable) |
| Active server down | from the standby, after 15 min |
| Server demoted | a returning old server finds a newer epoch at the agents and stays read-only |
| Certificate expiring | when automatic renewal doesn't work |
| restic too old | version below 0.17 |

Alerts close themselves as soon as the problem is fixed, and report that by email too.

## Architecture

```text
┌──────────────────────────── LAN (one subnet) ──────────────────────────────┐
│  Linux server                           VM                                 │
│  ┌──────────────────────┐   Replic.     ┌──────────────────────┐           │
│  │ skytender server     │──────────────▶│ skytender server     │           │
│  │ active, epoch N      │   (mTLS)      │ standby              │           │
│  │ Web UI · API · SQLite│               │ read-only · monitor  │           │
│  └──────────┬───────────┘               └──────────┬───────────┘           │
│             │ mDNS _cbackup._tcp                   │                       │
│             │ HTTPS + mTLS (fleet CA)              │ (read-only)           │
│     ┌───────┴───────┬───────────────┬──────────────┴──┐                    │
│  ┌──▼─────┐     ┌───▼────┐     ┌────▼───┐         ┌───▼────┐               │
│  │ Agent  │     │ Agent  │     │ Agent  │   ...   │ Agent  │               │
│  │ macOS  │     │ Linux  │     │ VM 1   │         │ VM 5   │               │
│  └──┬─────┘     └───┬────┘     └────┬───┘         └───┬────┘               │
└─────┼───────────────┼───────────────┼─────────────────┼────────────────────┘
      └──── restic ───┴──── rclone ───┴─────────────────┘
                 │                │                │
              pCloud           kDrive          Internxt
```

- **Agents are autonomous.** The server is only the control center; it collects status and events and pushes configuration out.
- **Trust comes from a dedicated fleet CA**, not from a particular server. The agents accept any server holding a certificate from this CA. That's why migration and standby work without pairing again.
- **Configuration is versioned** (revision) and bound to an epoch. Agents only accept newer configuration from the highest epoch they know.
- **Standard repos:** Each Node has its own restic repo per Target (`rclone:<remote>:<base path>/<node-id>`, base path `restic` by default). In an emergency, you can restore entirely without Skytender.

Background is in [PLAN.md](PLAN.md); the results of the individual phases are in [docs/](docs/).

## Installation

### Prerequisites

- macOS (Apple Silicon or Intel), Debian/Ubuntu, or Arch/EndeavourOS with systemd
- **restic ≥ 0.17** and a current **rclone** on every Node. How to install them on Arch, macOS, Debian ≥ 12 and Ubuntu ≥ 24.04 (whose packages are too old) is described in [Installing restic and rclone](docs/ROLLOUT.md#installing-restic-and-rclone).
- A shared subnet with mDNS (UDP 5353). Open ports:
  - 7443/tcp on every Node (agent)
  - 8443/tcp on the server (web UI)
  - 8444/tcp on the server (standby replication)
- To build: [Rust](https://rustup.rs); musl for the Linux packages, the Xcode command line tools for macOS

### Building packages

On a Mac, `./build-all.sh` builds all packages at once; individually:

| Target | Command | Result |
|---|---|---|
| Debian/Ubuntu | `packaging/debian/build-local.sh [amd64\|arm64]` (Linux or macOS; both if omitted) or `packaging/debian/build-lima.sh` (both, in Lima) | `dist/skytender_<ver>-1_<arch>.deb` |
| Arch/EndeavourOS | `packaging/arch/build.sh` (on Arch) or `packaging/arch/build-lima.sh` (x86_64 and aarch64, in Lima) | `dist/skytender-<ver>-1-<arch>.pkg.tar.zst` |
| macOS | `packaging/macos/build-pkg.sh` (with a Developer ID: see [packaging/README.md](packaging/README.md)) | `dist/skytender-installer-<ver>.dmg` (app), `dist/skytender-<ver>.pkg` |

### Installing the agent

```bash
sudo apt install ./skytender_<ver>-1_amd64.deb          # Debian/Ubuntu
sudo pacman -U skytender-<ver>-1-x86_64.pkg.tar.zst    # Arch
sudo installer -pkg skytender-<ver>.pkg -target /      # macOS (then grant Full Disk Access to /usr/local/bin/skytender)
```

The package sets up the agent, starts it and shows the **pairing code**. You can get it
again later with `sudo skytender agent pairing-code`.

On a Mac the easiest way is the app **Skytender Installer** (`skytender-installer-<ver>.dmg`): switch
**Agent** and **Server** on or off, and it installs, updates or removes them. You can also
double-click the `.pkg`: its Installation Type page offers **Agent**
(on by default) and **Server** (off), so one Mac can be agent, server or both. With Server
ticked, dialogs ask for a new fleet, a standby (with a fleet bundle picked in a file dialog) or
taking over from the active server. See [Skytender on macOS](docs/ROLLOUT.md#skytender-on-macos).

Coming from cbackup (up to 0.4.0)? The package migrates the installation in place, pairings
included; see [Upgrading from cbackup](packaging/README.md#upgrading-from-cbackup).

### Setting up the server

```bash
sudo skytender server setup --name home
```

This creates the fleet, hands the data directory to the server's system user (Linux:
`skytender`, created by the package; macOS: `_skytender`, created by `setup`) and starts the
service at every boot. A standby is set up the same way from a fleet bundle:
`sudo skytender server setup --import fleet.stbundle --standby <server>:8444`. On a Mac the
installer can do this too, see [Server or standby on a Mac](docs/ROLLOUT.md#server-or-standby-on-a-mac).

Then open `https://<server>:8443`, log in with the admin password shown, and pair the
agents listed under "Awaiting approval" using their code. [docs/ROLLOUT.md](docs/ROLLOUT.md)
describes the full procedure: Linux server first, then the VMs, then the MacBooks, plus the
standby, a staggered initial backup for large laptops, the emergency kit and updates.

### Removing

| System | Command | Kept |
|---|---|---|
| Debian/Ubuntu | `sudo apt remove skytender` | configuration, repo passwords, server data (also with `apt purge`; to delete them: `/etc/skytender`, `/var/lib/skytender*`) |
| Arch | `sudo pacman -R skytender` | the same |
| macOS | Skytender Installer: switch off Agent, Server or both; or `sudo /usr/local/share/skytender/uninstall.sh [--agent \| --server]` | configuration, repo passwords, server data, unless you choose to delete it too (`--purge`) |

Details for macOS: [Removing agent or server from a Mac](docs/ROLLOUT.md#removing-agent-or-server-from-a-mac).

## Command line

```text
skytender agent init [--name N] [--force]
                                       set up the agent (Node ID, agent.toml)
skytender agent run                      run the agent in the foreground (launchd/systemd)
skytender agent check                    check configuration, restic/rclone, repos, next runs
skytender agent status [--json]          running jobs, Plans, power, blockers
skytender agent run-now <plan>… [--all] [--wait]
                                       back up now; also prune:<target>, check:<target>, verify:<target>
skytender agent cancel <plan> | --job ID
                                       stop a running job; a stopped backup removes its uploaded data
skytender agent jobs [-n 20] [--plan P] [--json]
                                       history with upload and throughput
skytender agent snapshots <target>       Snapshots of a Target
skytender agent ls <target> <snapshot> [path]
                                       one directory level of a Snapshot
skytender agent restore <target> <snapshot> <path>… [--to DIR] [--overwrite never|if-newer|if-changed|always]
skytender agent pairing-code | unpair    pair / remove pairing
skytender agent events [--since N] [-n 100] | reload

skytender server setup [--name N] [--import F [--standby HOST:8444] [--ca-only]]
                                       as root: make this machine a server and start it
skytender server init [--name N]         new fleet: CA, certificates, database, admin password
skytender server run [--listen …] [--api-listen …]
skytender server set-password            change the admin password (reads from stdin)
skytender server export-bundle --out F [--no-db]
skytender server import-bundle F [--standby HOST:8444] [--ca-only]
skytender server promote                 make a standby or demoted server active
skytender server emergency-kit --out F   create the emergency kit

skytender kit open F [--out DIR]         open the emergency kit without a server
```

By default the agent configuration lives in `/etc/skytender/agent.toml` or
`/Library/Application Support/skytender/agent.toml`. `--config`/`SKYTENDER_CONFIG` and
`--data`/`SKYTENDER_SERVER_DATA` point elsewhere. Passphrases for the bundle and kit come from
`SKYTENDER_PASSPHRASE` or from stdin. Typed at a terminal, passphrases and the admin password
aren't shown, and new ones are asked twice; piped in, one line is read.

## Data

```text
Agent (Linux: /etc/skytender, /var/lib/skytender · macOS: /Library/Application Support/skytender)
├── agent.toml               Node identity, local paths (and Plans when running without a server)
├── rclone.conf              optional, otherwise root's rclone configuration (one distributed by the server takes precedence)
├── secrets/<target>.password repo passwords (0600) – belong in the emergency kit
└── state/                   (Linux: /var/lib/skytender)
    ├── agent.db             job history, Plan state, events (SQLite)
    ├── managed.json         configuration distributed by the server
    ├── rclone.conf          rclone configuration distributed by the server (0600, if uploaded)
    ├── rclone-tokens.json   access tokens renewed by the server (e.g. kDrive), written into rclone.conf
    ├── epoch                highest known epoch
    ├── identity/            key, certificate, fleet CA, pairing code
    └── restic-cache/

Server (Linux: /var/lib/skytender-server, user skytender · macOS: /Library/Application Support/skytender-server, user _skytender)
├── fleet/                   CA key, certificates, vault key (0600)
├── server.db                Nodes, Targets, Sources, Plans, history, alerts, encrypted secrets
└── role.json                active · standby · demoted
```

> [!IMPORTANT]
> Without the repo passwords the backups can't be read, and without the fleet CA every agent
> has to be paired again. So after setup, create the **emergency kit** and the **Fleet bundle**
> (Settings in the web UI) and keep them offline.

## Security

- **Connections:** Agent and server talk only over **mTLS** using certificates from their own fleet CA. The role (`agent`, `server`, `standby`) is embedded in the certificate and checked during the TLS handshake itself.
- **Pairing** uses **SPAKE2** with the pairing code. Both sides confirm the fingerprints of both certificates. Nobody can guess the code offline, a man in the middle is detected, and after 5 failed attempts the agent generates a new code. The agent's key never leaves the Node.
- **Privileges:** The server runs as the unprivileged user `skytender` inside a systemd sandbox. The agent runs as root so restic can read everything.
- **Secrets:** Repo passwords are stored on the Node as files with mode 0600, and encrypted on the server (ChaCha20-Poly1305). The bundle and the emergency kit are encrypted with argon2id and ChaCha20-Poly1305, and the passphrase must be at least 12 characters long.
- **Web UI:** HTTPS only; admin password hashed with argon2; session cookie `HttpOnly`, `Secure`, `SameSite=Strict`.
- **Certificates** are renewed by the server itself, well before they expire.

## Development

```bash
cargo test                      # all tests (workspace)
cargo clippy --all-targets      # lints
cargo fmt --all                 # format (settings in rustfmt.toml)
cargo build --release           # target/release/skytender
```

| Crate | Contents |
|---|---|
| `skytender-proto` | configuration schema, API types, events, status |
| `skytender-pki` | fleet CA, rustls configurations, SPAKE2 pairing, HTTP over TLS, mDNS, encrypted containers |
| `skytender-agent` | scheduler, restic runner, maintenance, restore, SQLite, agent API |
| `skytender-server` | database, discovery, polling and config push, alerts, replication, bundle, emergency kit, web UI (askama + htmx) |
| `skytender` | command line |

To try things out without installing, you can start the agent and server with their own
paths. The Targets then point at a local directory, for example (`remote = ":local"`):

```bash
cargo run -- agent -c /tmp/cb/agent.toml init
cargo run -- agent -c /tmp/cb/agent.toml run
cargo run -- server init --data /tmp/cb-server && cargo run -- server run --data /tmp/cb-server --listen 127.0.0.1:8443
```

The screenshots in this README are rendered from the real templates with invented sample
data; after changing the web UI, regenerate them with `docs/screenshots/render.sh`
(needs Google Chrome).

`SKYTENDER_LOG=debug` makes the output more verbose. `SKYTENDER_CERT_RENEW_DAYS` raises the
threshold for renewing agent certificates (default 60 days) for testing.
[tests/manual/sleepwake.sh](tests/manual/sleepwake.sh) tests the sleep behavior on a
MacBook.

<details>
<summary>History</summary>
<br>

The project was built in six phases, each with its own acceptance criteria and test log:

| Phase | Contents | Results |
|---|---|---|
| 0 – Spike | mDNS, fleet CA/mTLS, throughput of the three clouds, Full Disk Access | [spike/SPIKE-RESULTS.md](spike/SPIKE-RESULTS.md) |
| 1 – Agent | schedules, laptop conditions, restic runner, history | [docs/PHASE1-AGENT.md](docs/PHASE1-AGENT.md) |
| 2 – Server | web UI, pairing, config push, alerts | [docs/PHASE2-SERVER.md](docs/PHASE2-SERVER.md) |
| 3 – Maintenance & Restore | forget/prune/check, Snapshot browser, Restore | [docs/PHASE3-MAINTENANCE.md](docs/PHASE3-MAINTENANCE.md) |
| 4 – Migration & standby | bundle, replication, promotion, emergency kit | [docs/PHASE4-HA.md](docs/PHASE4-HA.md) |
| 5 – Packaging & rollout | .deb, Arch, macOS, certificate renewal | [docs/PHASE5-PACKAGING.md](docs/PHASE5-PACKAGING.md) |

</details>

## License

Skytender is licensed under the [MIT License](LICENSE).
