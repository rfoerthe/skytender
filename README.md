<div align="center">

<img src="docs/branding/skytender-mark.svg" alt="" width="80">

# Skytender

**Manage restic backups for macOS and Linux from one web dashboard.**

Each machine sends encrypted backups directly to storage through rclone.<br>
Schedules run locally, even when the management server is offline.

[![macOS](https://img.shields.io/badge/macOS-arm64%20%7C%20x86__64-000000?logo=apple&logoColor=white)](#prerequisites)
[![Linux](https://img.shields.io/badge/Linux-Debian%20%7C%20Ubuntu%20%7C%20Arch-FCC624?logo=linux&logoColor=black)](#prerequisites)
[![restic](https://img.shields.io/badge/restic-%E2%89%A5%200.17-2F6DB5)](https://restic.net)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

[Download](https://github.com/rfoerthe/skytender/releases/latest) ·
[Installation](#installation) ·
[First backup](#your-first-backup) ·
[Features](#features) ·
[Recovery](#recovery) ·
[Command line](#command-line) ·
[Development](#development)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dashboard-dark.png">
  <img src="docs/screenshots/dashboard.png" alt="The dashboard shows a failed backup on studio-mac alongside a live upload from workstation." width="960">
</picture>

[Light dashboard](docs/screenshots/dashboard.png) · [Dark dashboard](docs/screenshots/dashboard-dark.png) · [Release notes](CHANGELOG.md)

</div>

## What's new in 2.0.1

The web certificate can now cover a full LAN name such as `backup.lan.internal`
even when the operating system reports only `backup`. Skytender checks local DNS
search domains for a name that points to the server. You can also
[set the name explicitly](docs/ROLLOUT.md#web-certificate-names) with `SKYTENDER_WEB_FQDN`.

**Upgrading from 2.0.0?** [Update the management server and any standby](docs/ROLLOUT.md#updates).
Each server replaces its web certificate if a name is missing. The fleet CA and
pairings stay the same. Agent-only nodes can keep running 2.0.0. If the server
also runs an agent, choose a time when it is idle because the package restarts both services.

## Installation

A **node** is a machine running the Skytender agent. One management server can look
after many nodes on your LAN. For a first installation, run the server and an agent
on the same machine. Both roles and the web UI ship in one executable.

### Prerequisites

- macOS on Apple Silicon or Intel, or Debian, Ubuntu, Arch Linux or EndeavourOS with systemd.
- [restic 0.17 or newer and a current rclone](docs/ROLLOUT.md#installing-restic-and-rclone)
  on each node. The server also uses rclone to refresh OAuth tokens.
- Allow mDNS discovery on the local subnet (UDP 5353). The server connects to agents
  on TCP 7443. Browsers connect to the server on TCP 8443, and an optional standby
  connects to the active server on TCP 8444.

### Installing the agent

Download the package for your system from [GitHub Releases](https://github.com/rfoerthe/skytender/releases).
Run the matching command from the download directory. The Linux examples use x86-64.
For ARM64, choose `arm64` on Debian or Ubuntu and `aarch64` on Arch.

| System | Installation |
|---|---|
| Debian / Ubuntu | `sudo apt install ./skytender_2.0.1-1_amd64.deb` |
| Arch / EndeavourOS | `sudo pacman -U ./skytender-2.0.1-1-x86_64.pkg.tar.zst` |
| macOS | Open `skytender-installer-2.0.1.dmg` and select **Agent**, **Server** or both. |
| macOS over SSH | `sudo installer -pkg skytender-2.0.1.pkg -target /` installs the command and agent. |

On macOS, grant **Full Disk Access** to `/usr/local/bin/skytender` so the agent can
read protected folders. See [Skytender on macOS](docs/ROLLOUT.md#skytender-on-macos)
for installer options.

### Setting up the server

On the machine that will manage your backups, create a fleet once. Skip this step if
you selected **Server** in the Mac installer or already have a server.

```bash
sudo skytender server setup --name home
```

Save the admin password shown during setup. Open `https://<server>:8443` with your
server's hostname and sign in. The server starts automatically at boot.
For a full LAN name such as `backup.lan.internal`, see [web certificate names](docs/ROLLOUT.md#web-certificate-names)
for automatic discovery, the `SKYTENDER_WEB_FQDN` override and how to trust the fleet CA.

<details>
<summary>Sign-in screen</summary>

<p align="center"><img src="docs/screenshots/login.png" width="520" alt="Skytender sign-in screen with the admin password field"></p>
</details>

## Your first backup

1. **Pair a node.** On the node, run `sudo skytender agent pairing-code`. Enter the
   eight-character code under **Dashboard → Awaiting approval** and choose **Pair**.
   Pair the server's own agent the same way if you want to back it up.
2. **Choose storage.** Under **Targets → rclone configuration**, upload an `rclone.conf`
   with the remote you want to use. Run `rclone config file` to locate it. The server
   distributes the configuration to all managed nodes, so include only the remotes
   they should have access to.
   Choose **Add target**, select the remote and keep the default base path `restic`.
   For a local test, choose local storage and an absolute path on the node outside
   the source directory instead.
3. **Choose files.** Click the node's name, add a **Source** and specify the paths
   to include. Start with a small folder that contains a file you can check later.
4. **Create a plan.** Link the source to the target, choose a schedule and save.
   Select **Back up now**. The agent creates the repository and its password on the
   first run. Watch progress on the dashboard.
5. **Test a restore.** Open the snapshot ID in **Recent runs**, select a file and
   choose **Restore selected**. Keep the default destination, then compare the
   restored copy with the original on the node.

> [!IMPORTANT]
> In **Settings**, check that the server has collected the node's repository passwords.
> Download the **emergency kit** and **fleet bundle** and keep them offline. Refresh
> the kit when you add repositories or change credentials. [See what each file recovers](#recovery).

For a larger fleet, the [rollout guide](docs/ROLLOUT.md) covers cloud configuration,
staggered initial backups, MacBooks, virtual machines and standby servers.

## Features

### Dashboard and node inspector

In the dashboard above, `studio-mac` needs a new rclone token while `workstation`
is still uploading. The inspector shows the failed plan beside the fleet, and the
graph shows the last 16 minutes of the transfer.

- Check online nodes, healthy plans, data uploaded in the last 24 hours and the plan
  that has gone longest without a successful backup.
- Filter by name, address or operating system and compare the last 14 runs. Select
  a row to inspect alerts and plans. Your filter and selection survive auto-refresh.
- Follow running jobs. For backups reporting upload speeds, the graph starts with
  the second reading and shows up to 30 minutes. The server samples during normal
  polls and keeps the readings in memory.
- Click a node name to see schedules, blockers and events. Search **Recent runs**
  by run number, snapshot ID or error text. Bookmark a filtered view to return to it.
  Use **Show unchanged** to include scheduled backups that found no changes.

### Schedules and storage

| Setting | Example |
|---|---|
| Source | Back up `/home/alex`, excluding caches and `node_modules`. |
| Target | Use a pCloud, Internxt or kDrive remote. Each node gets its own restic repository under the target's base path. |
| Server plan | Run at 01:00 local time with `0 1 * * *`. After downtime, the agent catches up once. |
| Laptop plan | Back up at least every 24 hours between 08:00 and 23:00, on AC power, after a wake delay. |
| Bandwidth | Limit upload speed by plan and time of day. |

The agent retries failed runs. Use **Stop** to cancel a backup and have the agent
clean up its upload. A cancelled backup waits for the next regular run. On macOS,
the agent keeps the machine awake during a job. Closing the lid on battery still
puts the Mac to sleep.

<table>
  <tr>
    <td width="50%" valign="top"><a href="docs/screenshots/node.png"><img src="docs/screenshots/node.png" alt="Workstation with a running backup, two plans, recent runs and agent events"></a></td>
    <td width="50%" valign="top"><a href="docs/screenshots/target.png"><img src="docs/screenshots/target.png" alt="pCloud target with a repository preview and maintenance schedules"></a></td>
  </tr>
  <tr>
    <td align="center">Node activity and run history</td>
    <td align="center">Storage and maintenance settings</td>
  </tr>
</table>

### Maintenance and restore

Each agent maintains its repositories on the target's schedule in local time.

| Task | Default schedule | Operation |
|---|---|---|
| Clean up | Sunday at 05:00 | Apply each plan's retention with `restic forget`, then free unused space with `prune`. |
| Check | Wednesday at 06:00 | Check repository structure with `restic check`. |
| Data check | First day of the month at 07:00 | Read and verify a sample with `restic check --read-data-subset=5%`. |

Default retention keeps 7 daily, 4 weekly, 12 monthly and 3 yearly snapshots per plan.
Deleting a plan lets you keep its backups. Under **Maintenance & Snapshots**, you
can find snapshots left by deleted or renamed plans, recreate a plan to manage them
again or explicitly delete them.

<p align="center"><img src="docs/screenshots/restore.png" alt="Snapshot browser showing files in /home/alex and the default restore destination" width="900"></p>

Restores run on the node. By default, restic recreates the original paths in a new
folder under `/var/tmp/skytender-restore`. You can also choose a custom directory
or `/` for the original location. For existing files, choose **never**, **if newer**,
**if changed** or **always**. Restores queued behind maintenance survive an agent restart.

### Alerts and history

Set up SMTP in **Settings** and send a test email. The server reports failures and
recoveries. A disconnected agent can also send mail directly if backups keep failing,
so each node needs access to the SMTP server for that fallback.

<details>
<summary>When alerts open</summary>

| Alert | Condition |
|---|---|
| Backup or cleanup failed | Two consecutive failures |
| Backup overdue | Half an interval after a missed cron slot, or three intervals without success for an interval plan. A closed time window can extend the deadline. After downtime the agent gets three hours of cumulative online time to catch up. |
| Repository check failed | On the first failure, including restic's repair hint when available |
| Deleting backups failed | The agent exhausted its retries |
| Missing remote or expired credentials | A required remote is missing or the server cannot renew its OAuth token |
| Configuration rejected | A node refuses a configuration update |
| Node unreachable | After 168 hours by default |
| Active server down | The standby cannot reach it for 15 minutes |
| Server demoted | A returning server detects a newer epoch |
| Certificate expiring | Automatic renewal has failed |
| restic too old | The installed version is below 0.17 |

</details>

By default the server keeps 180 days of run history and events. It retains failed,
interrupted and warning runs, and the latest run of each plan. This setting is
independent of snapshot retention in storage.

## Recovery

Download both files from **Settings** and store their passphrases separately.

| What you need to recover | What to keep | How to use it |
|---|---|---|
| Files without a running Skytender server | **Emergency kit** (`.stkit`) with collected repository passwords and rclone configurations | `skytender kit open backup.stkit` prints credentials and restic instructions. Use `--out DIR` to write the rclone configurations. |
| The management server, including existing pairings | **Fleet bundle** (`.stbundle`) with the fleet CA, vault key and, by default, database | Import it on a replacement server or use it to create a standby. Keep the bundle private. It grants control of the fleet. |

**Standby.** On a second machine with Skytender installed, import a fleet bundle
and point it at the active server. Substitute your bundle filename and server name.

```bash
sudo skytender server setup --import fleet.stbundle --standby primary.local:8444
```

The standby replicates the database every five minutes. If the active server fails,
choose **Promote** in the standby's settings. Promotion advances the fleet epoch.
Once agents have seen the new epoch, they reject configuration from the former server.
A returning server that detects the newer epoch becomes read-only.

<details>
<summary>Settings, recovery downloads and alert history</summary>

<p align="center"><img src="docs/screenshots/settings.png" alt="Settings showing the server role, collected repository passwords, fleet bundle options, email settings and alerts" width="900"></p>
</details>

## Architecture

```text
Browser ── HTTPS ──▶ Management server ── replication ──▶ Standby (optional)
                     │
                     │ schedules, configuration, status and events (mTLS)
                     ├──▶ macOS agent ── restic + rclone ──▶ repository A
                     └──▶ Linux agent ── restic + rclone ──▶ repository B
```

- **Backup data goes directly from each node to storage.** The server discovers agents
  via mDNS (`_cbackup._tcp`), polls their status and distributes versioned configuration.
  Each agent keeps its schedule, job history and repository credentials locally.
  You can also define targets, sources and plans in `agent.toml` for standalone use.
- **Each node has a repository per target.** A typical URL is
  `rclone:pcloud:restic/<node-id>`. The agent initializes the repository on first use
  and runs restic through a private rclone socket.
- **Central rclone configuration is optional.** An uploaded `rclone.conf` takes precedence
  over local configuration. The server stores it encrypted and distributes it to the
  nodes. For supported OAuth remotes such as kDrive, the server refreshes tokens and
  sends agents only the current access token. See the [rollout guide](docs/ROLLOUT.md)
  for token setup.

## Command line

These examples use an installed agent, a plan named `home` and a target named `pcloud`.
Replace the snapshot ID and file path with values from your own node.

```bash
sudo skytender agent check
sudo skytender agent status --json
sudo skytender agent run-now home --wait
sudo skytender agent jobs --plan home -n 10
sudo skytender agent snapshots pcloud
sudo skytender agent ls pcloud 4be81d0c /home/alex
sudo skytender agent restore pcloud 4be81d0c /home/alex/notes.md
```

`run-now` bypasses laptop conditions. Use `sudo skytender agent cancel home` to stop
the job. For maintenance, replace the plan name with `prune:pcloud`, `check:pcloud`
or `verify:pcloud`.

<details>
<summary>More commands and configuration overrides</summary>

| Command | Purpose |
|---|---|
| `skytender agent init` / `run` | Create a node identity and configuration, or run the agent in the foreground. |
| `skytender agent pairing-code` / `unpair` | Show the code or remove a pairing. Stop the agent before unpairing. |
| `skytender agent events --since 100` / `reload` | Read buffered events or reload the configuration. |
| `skytender server init` / `run` | Create a fleet or run the server in the foreground. |
| `skytender server set-password` | Change the admin password. |
| `skytender server export-bundle --out fleet.stbundle` | Export the fleet. Use `--no-db` for a keys-only bundle. |
| `skytender server import-bundle fleet.stbundle` | Import a bundle into a new data directory. |
| `skytender server promote` | Promote a standby or demoted server. Stop the service before using this CLI command. |
| `skytender server emergency-kit --out backup.stkit` | Export credentials for recovery. |

Use `--config` or `SKYTENDER_CONFIG` for a different agent configuration and `--data`
or `SKYTENDER_SERVER_DATA` for a different server directory. The bundle and kit
commands read passphrases from the terminal, standard input or `SKYTENDER_PASSPHRASE`.
Use `--help` on any subcommand for its full syntax.

</details>

## Data

| Default location | Linux | macOS |
|---|---|---|
| Agent configuration | `/etc/skytender` | `/Library/Application Support/skytender` |
| Agent state | `/var/lib/skytender` | `/Library/Application Support/skytender/state` |
| Server data | `/var/lib/skytender-server` | `/Library/Application Support/skytender-server` |

- **Agent configuration** contains `agent.toml`, optional local `rclone.conf` and
  `secrets/<target>.password`. Repository password files have mode `0600`.
- **Agent state** contains `agent.db`, `managed.json`, distributed rclone configuration
  and tokens, the current epoch, `identity/` and the restic cache.
- **Server data** contains `fleet/` with the CA, certificates and vault key,
  `server.db` with configuration, history, alerts and encrypted secrets, and `role.json`.

### Removing

Use `sudo apt remove skytender` on Debian or Ubuntu and `sudo pacman -R skytender`
on Arch. On macOS, switch off the roles in **Skytender Installer** or use
`sudo /usr/local/share/skytender/uninstall.sh`. By default these commands keep local
configuration, repository passwords and server data. See
[removing roles on macOS](docs/ROLLOUT.md#removing-agent-or-server-from-a-mac)
and [upgrading from cbackup](packaging/README.md#upgrading-from-cbackup).

## Security

- Pairing uses SPAKE2 with an eight-character code and binds the exchange to both
  certificate fingerprints. The agent generates a new code after five failed attempts.
- Paired agents and servers use mutual TLS with the fleet CA. The web UI uses HTTPS,
  Argon2 password hashing and `HttpOnly`, `Secure`, `SameSite=Strict` session cookies.
- The server runs as `skytender` on Linux or `_skytender` on macOS. The agent runs as
  root to read the selected files. Restrict access to the dashboard and recovery files.
- The server encrypts repository credentials with ChaCha20-Poly1305. The emergency kit
  and fleet bundle use Argon2id and ChaCha20-Poly1305 with a minimum passphrase length
  of 12 characters.

## Development

Build from the workspace root with a Rust toolchain that supports the 2024 edition.

```bash
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo fmt --all -- --check
cargo build --release --locked -p skytender
target/release/skytender --version
```

### Building packages

| Target | Build command |
|---|---|
| Debian / Ubuntu | `packaging/debian/build-local.sh` for amd64 and arm64, or pass one architecture |
| Arch / EndeavourOS | `packaging/arch/build.sh` on Arch or `packaging/arch/build-lima.sh` on macOS |
| macOS | `packaging/macos/build-pkg.sh` for the universal package and installer app |

Packages land in `dist/`. On a Mac, `./build-all.sh` builds all platforms.
See [packaging instructions](packaging/README.md) for cross-compilation, signing and notarization.

### Workspace and screenshots

Render the dashboard, login, node, target, restore and settings pages with
`docs/screenshots/render.sh`. The script runs the screenshot test with invented
data, then uses headless Google Chrome to capture the real templates. Set `CHROME`
to the browser executable if it is outside the default macOS location.

| Crate | Contents |
|---|---|
| `skytender-proto` | configuration schema, API types, events, status |
| `skytender-pki` | fleet CA, rustls configurations, SPAKE2 pairing, HTTP over TLS, mDNS, encrypted containers |
| `skytender-agent` | scheduler, restic runner, maintenance, restore, SQLite, agent API |
| `skytender-server` | database, discovery, polling and config push, alerts, replication, bundle, emergency kit, web UI (askama + htmx) |
| `skytender` | command line |

### Running locally

Run these commands in one terminal and save the password printed by `init`.
The development server uses a temporary data directory and listens on localhost.

```bash
export SKYTENDER_SERVER_DATA="$(mktemp -d)"
cargo run -- server init
cargo run -- server run --listen 127.0.0.1:8443 --api-listen 127.0.0.1:8444
```

In another terminal, start an agent with a separate configuration. Use a local
target on the test node for a trial backup.

```bash
export SKYTENDER_CONFIG="$(mktemp -d)/agent.toml"
cargo run -- agent init
cargo run -- agent run
```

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
