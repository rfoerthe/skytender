# Rollout

Order per the plan: **Linux server → VM host and VMs → MacBooks**, with the 1.2 TB MacBook last and with a staggered initial backup. Each step can be verified on its own before the next one begins.

## 0. Preparation (one-time)

**Build the packages** (source tree, see [packaging/README.md](../packaging/README.md)). On the Mac, `./build-all.sh` builds them all at once; individually:

| Target | Command | Result |
|---|---|---|
| Debian/Ubuntu | `packaging/debian/build-local.sh` (amd64 and arm64, also builds the static binary; Linux with musl-gcc or macOS with zig + cargo-zigbuild), or both architectures in the Lima VM `debian`: `packaging/debian/build-lima.sh` | `dist/skytender_<ver>-1_<arch>.deb` |
| Arch/EndeavourOS | `packaging/arch/build.sh` on Arch, on the Mac `packaging/arch/build-lima.sh` (Lima VM, x86_64 + aarch64) | `dist/skytender-<ver>-1-<arch>.pkg.tar.zst` |
| macOS | `packaging/macos/build-pkg.sh` after [signing and notarization setup](../packaging/README.md#macos-signing-and-notarization) | `dist/skytender-<ver>.pkg` (Apple Silicon, arm64) |

**restic ≥ 0.17 and rclone with Internxt support on every node**, see [Installing restic and rclone](#installing-restic-and-rclone) below.

**Network:** one subnet, mDNS (UDP 5353) allowed. Required inbound ports:
- on every node **7443/tcp** (agent API)
- on servers **8443/tcp** (web UI) and **8444/tcp** (standby replication)

VMs need *bridged networking*, not NAT.

**Cloud assignment** (phase 0): pCloud and Internxt daily, kDrive weekly, `connections = 16`.

### Installing restic and rclone

Every node (and the server, which renews OAuth tokens with rclone) needs **restic ≥ 0.17** and a **current rclone** – the Internxt backend only exists in recent releases. With an older restic, Skytender aborts and the server raises the "restic too old" alarm.

| System | restic | rclone |
|---|---|---|
| Arch/EndeavourOS | `sudo pacman -S restic rclone` (packages are current) | same |
| macOS | `brew install restic rclone` | same |
| Debian ≥ 12, Ubuntu ≥ 24.04 | official binary, see below | official `.deb`, see below |

The agent looks for both programs in `PATH` and then in `/opt/homebrew/bin`, `/usr/local/bin`, `/usr/bin` and `/bin`. A different location can be set with `restic = "…"` / `rclone = "…"` in the `[agent]` section of `agent.toml`.

#### Debian ≥ 12 and Ubuntu ≥ 24.04

The distribution packages are too old: Debian 12 ships restic 0.14, Ubuntu 24.04 restic 0.16, and the rclone packages (1.60) are too old for Internxt. So install the official builds from the restic and rclone projects. The commands below work on `amd64` and `arm64`, always fetch the latest release and verify its SHA-256 checksum.

Tools needed for the download:

```bash
sudo apt install curl bzip2 ca-certificates
```

**restic** – official binary from [github.com/restic/restic/releases](https://github.com/restic/restic/releases) to `/usr/local/bin/restic`:

```bash
sudo apt remove restic   # if the distribution package is installed
ARCH=$(dpkg --print-architecture)
VER=$(curl -fsSL https://api.github.com/repos/restic/restic/releases/latest | sed -n 's/.*"tag_name": *"v\([^"]*\)".*/\1/p')
cd "$(mktemp -d)"
curl -fsSLO "https://github.com/restic/restic/releases/download/v${VER}/restic_${VER}_linux_${ARCH}.bz2"
curl -fsSLO "https://github.com/restic/restic/releases/download/v${VER}/SHA256SUMS"
grep " restic_${VER}_linux_${ARCH}.bz2\$" SHA256SUMS | sha256sum -c -
bunzip2 "restic_${VER}_linux_${ARCH}.bz2"
sudo install -m 0755 "restic_${VER}_linux_${ARCH}" /usr/local/bin/restic
restic version
```

Later updates: `sudo restic self-update` (the official binary downloads the new release and checks its signature).

> Newer releases (e.g. Debian 13) may already ship restic ≥ 0.17: if `apt-cache policy restic` shows such a candidate, `sudo apt install restic` is enough.

**rclone** – official `.deb` from [rclone.org/downloads](https://rclone.org/downloads/). It replaces the distribution package of the same name, and `apt upgrade` won't downgrade it later:

```bash
ARCH=$(dpkg --print-architecture)
VER=$(curl -fsSL https://downloads.rclone.org/version.txt | sed 's/^rclone v//')
cd "$(mktemp -d)"
curl -fsSLO "https://downloads.rclone.org/v${VER}/rclone-v${VER}-linux-${ARCH}.deb"
curl -fsSLO "https://downloads.rclone.org/v${VER}/SHA256SUMS"
grep " rclone-v${VER}-linux-${ARCH}.deb\$" SHA256SUMS | sha256sum -c -
sudo apt install "./rclone-v${VER}-linux-${ARCH}.deb"
rclone version
```

Later updates: run the same commands again.

Then check on the node that Skytender finds both programs in the right version: `sudo skytender agent check`.

## 1. Linux server (active server + agent)

```bash
sudo apt install ./skytender_<ver>-1_amd64.deb          # or: sudo pacman -U skytender-<ver>-1-x86_64.pkg.tar.zst
# The package sets up and starts the agent; the pairing code is in the output
sudo skytender server setup --name home                 # fleet CA, starts the server; note down the admin password
```

1. Open the **web UI** at `https://<server>:8443` and log in. See [Web certificate names](#web-certificate-names) for DNS and browser trust.
2. Enter the SMTP details under **Settings → SMTP** and send a test email. The SMTP server must be reachable from all nodes, because in an emergency the agents send email themselves.
3. **Upload the rclone configuration:** Targets → rclone configuration → upload your own `rclone.conf` (path: `rclone config file`). The server distributes it to all nodes, where it's stored as `/var/lib/skytender/rclone.conf` or `/Library/Application Support/skytender/state/rclone.conf` (0600). Without an upload, the local configuration still applies (`sudo rclone config` or `/etc/skytender/rclone.conf`). The server renews **kDrive** tokens (and those of other OAuth remotes with refresh tokens) itself and only hands the nodes the currently valid access token – no `rclone config reconnect` per node. So that the server doesn't compete with your own machine for the same token, get a separate one for it: run `rclone authorize "kdrive"` and paste the output under Targets → rclone configuration → "Insert a new token". The server needs rclone and internet access for this.
4. Create the **targets** (Targets → Add target); the remote dropdown lists the remotes of the uploaded `rclone.conf`:

   | Name | Remote | Base path | Parallel rclone connections | Pack size (MiB) |
   |---|---|---|---|---|
   | pcloud | pcloud | restic | 16 | 16 |
   | internxt | internxt | restic | 16 | 16 |
   | kdrive | kdrive | restic | 16 | 16 |

   The pack size applies to every node on the target. If one of them has a large repo (from about 500 GB), 64 leaves about a quarter of the files there. A running job then needs up to about 1.1 GB of temporary space with 16 connections, but never more than the new data it uploads, so nodes with small backups hardly notice. Don't move a node to another target just for this: a new target has its own repo password, so its backups start over in a new repo.

   The form shows the repository each node gets, e.g. `rclone:pcloud:restic/<node ID>`. The maintenance times (Sun 05:00 cleanup, Wed 06:00 check, 1st of the month data check) can stay as they are.
5. **Pair the server's own agent** (Dashboard → "Awaiting approval" → code), then create a source and plans, e.g.:
   - Source `system`: `/etc`, `/root`, `/home`, `/srv`, "one file system"
   - `system-pcloud` cron `0 1 * * *`, `system-internxt` cron `0 3 * * *`, `system-kdrive` cron `0 4 * * 0`
6. Kick off the first runs with **"Back up now"** and check them in the history: upload, Mbit/s, retries.
7. Download the **fleet bundle and emergency kit** (Settings) and store them offline.

### Web certificate names

For a server called `backup`, the web certificate covers `backup`, `backup.local`,
`localhost`, `127.0.0.1` and the server's LAN IPv4 addresses. A fully qualified
system hostname is included as well.

When the system reports only a short name, Skytender can still discover a name
such as `backup.lan.internal`. It checks the `search` or `domain` setting in
`/etc/resolv.conf` and adds the first candidate under `.internal`, `.home.arpa`,
`.lan` or `.local` that resolves to one of the server's LAN IPv4 addresses.
A DNS timeout does not prevent startup.

For another domain or a specific DNS alias, set `SKYTENDER_WEB_FQDN` in the
**server service's environment** and restart the service. This replaces the
automatic search. Use a single hostname you control, without a scheme, port or
wildcard. Configure DNS separately so that clients can resolve it. On Linux,
use `sudo systemctl edit skytender-server.service` to add a drop-in like this one.

```ini
[Service]
Environment=SKYTENDER_WEB_FQDN=backup.example.org
```

At startup and once a day the server checks the names on its web certificate.
If a name is missing, it issues a replacement under the same fleet CA. No agent
update or manual certificate deletion is needed. A temporary lookup failure alone
does not replace a valid certificate.

The browser also needs to trust the fleet CA. Obtain its public certificate
(`fleet/ca.pem` in the server data directory) through a trusted channel, or verify
the fingerprint of the download from `https://<server>:8443/ca.pem` against the
server copy before trusting it. Never distribute `ca.key`.

## 2. VM host and VMs

Install the package on each system (Debian/Ubuntu `.deb`, Arch `.pkg.tar.zst`), set up rclone for root, then pair in the UI.

- **VM host:** exclude VM images. `/var/lib/libvirt/images` is already excluded by default; add your own image paths as excludes.
- **VMs:** stagger the start times (e.g. 01:00, 01:15, 01:30 …) so that ten nodes don't share the 500 Mbit/s at the same time. For small VMs, don't change `connections` on the target; just leave `max_parallel_jobs = 1` per node. restic and rclone with 16 connections need about 0.5 GB of RAM.
- **Standby on a VM:** install the package, then:

  ```bash
  sudo skytender server setup --import /path/fleet.stbundle --standby <server>:8444
  ```

  The standby UI shows the blue standby banner. If the server goes down: standby → Settings → Promotion.
  The standby (or the server) can also run on a Mac, see [Server or standby on a Mac](#server-or-standby-on-a-mac).

## 3. MacBooks (the 1.2 TB MacBook last)

```bash
brew install restic rclone
sudo installer -pkg skytender-<ver>.pkg -target /       # the pairing code is in the output
```

Or double-click the `.pkg` and keep the default choice **Agent** (see [The installer](#the-installer-package)).

1. Grant **Full Disk Access** to `/usr/local/bin/skytender`: System Settings → Privacy & Security → Full Disk Access → "+", then ⌘⇧G. restic inherits it (phase 0). With a Developer ID signature, the permission survives updates.
2. **rclone:** comes with the central rclone.conf from the server (see above). Without it: `sudo rclone config`, or your own configuration as `/Library/Application Support/skytender/rclone.conf` (mode 0600). The server supplies the kDrive token; while on the road without a connection to the server, it stays valid for at most 2 hours, after which kDrive waits until the next contact.
3. **Pair and create a source:** source `home`: `/Users/<name>`. Caches, trash and `.cache` are already excluded; add `**/node_modules`, `**/.venv` and VM or Docker images as needed.
4. **Plans for laptops:**
   - `home-pcloud`: every `24h`, window `08:00-23:00`, wake delay `10m`
   - `home-internxt`: same
   - `home-kdrive`: every `7d`, AC power only

   Limit bandwidth during the day if needed (e.g. 20000 KiB/s ≈ 160 Mbit/s between 08:00 and 22:00).

### Staggered initial backup of the 1.2 TB MacBook

Extrapolation from phase 0 over a wired connection: pCloud ≈ 7 h, Internxt ≈ 19 h, kDrive 22–61 h.

1. At first, leave **only `home-pcloud` active** and create the other plans with "active" turned off. Leave the Mac running overnight on AC power and on a wired connection. The UI shows "Initial backup" along with the progress.
2. Interruptions are no problem: interrupted runs count as "will resume", and restic skips anything already uploaded, except for the last few minutes before the interruption.
3. Once pCloud is done, activate `home-internxt`, then `home-kdrive`.
4. Only then set the daytime bandwidth rule.

## 4. After the rollout

- **Regenerate the emergency kit:** Settings shows whether secrets are available from all nodes. Then renew the **fleet bundle**. Store both offline.
- **Restore test:** on each node type, restore a file once via the UI (Snapshots → Browse).
- **Internxt:** the session token expires on **2026-12-06**. On that day, check whether backups keep running; otherwise run `rclone config reconnect internxt:` on each node.
- Check the alarm thresholds (Settings): "unreachable" 168 h, agent email after 24 h without a server.

## Skytender on macOS

### The installer app

Open `skytender-installer-<ver>.dmg` and start **Skytender Installer** (macOS 13 or later; it needn't be copied to Applications). It shows what is on this Mac, with a switch each for **Agent** and **Server**:

- **Switch on** to install. For the server it asks for the role on the next page (new fleet, standby, take over, or the earlier server whose data was kept), as described in [Server or standby on a Mac](#server-or-standby-on-a-mac).
- **Switch off** to remove. The data stays unless you tick **Also delete its data**. Data kept from an earlier installation can be deleted the same way later.
- **Leave as is** to update: if the app is newer than the installed version, **Continue** updates what is there.
- **Uninstall Skytender…** switches both off. Once neither is left, the `skytender` command goes too.

Before anything happens, a page lists every change; deleting data needs an extra confirmation. Then macOS asks for an administrator password. A new fleet's admin password, the web UI's address and the pairing code are shown at the end; the admin password isn't shown again. The app never replaces a newer version, and an installation of cbackup has to be updated before it can be removed.

### The installer package

For Terminal and remote installation; the app uses it too. You can also double-click `skytender-<ver>.pkg`. On the **Installation Type** page you choose what this Mac does:

| Choice | Default | What it does |
|---|---|---|
| Skytender command | always | `/usr/local/bin/skytender`, the documentation and `uninstall.sh` in `/usr/local/share/skytender/` |
| **Agent** | on | backs up this Mac: launchd job `de.skytender.agent` (root), set up and started right away; the pairing code is in the install log and comes from `sudo skytender agent pairing-code` |
| **Server** | off | the web UI and management; asks in dialogs during the installation, see [Server or standby on a Mac](#server-or-standby-on-a-mac). Ticked and greyed out on a Mac that already is a server |

Tick both for a Mac that runs the server and is backed up itself. After the installation of the agent: Full Disk Access, pairing and rclone, as in [3. MacBooks](#3-macbooks-the-12-tb-macbook-last).

**In Terminal**, `sudo installer -pkg skytender-<ver>.pkg -target /` installs the defaults (command and agent) and shows no dialogs; set up a server afterwards with `sudo skytender server setup`. To leave out the agent, see [packaging/README.md](../packaging/README.md#macos-installer-package).

### Server or standby on a Mac

The plan puts both servers on Linux, but the server also runs on macOS. Pick a Mac that stays on and in the LAN, such as a Mac mini, not a laptop: the standby has to notice when the active server fails, and alerts and kDrive token renewal only work while the server runs. The server renews OAuth tokens (kDrive) with rclone: `brew install rclone`.

**In the installer:** tick **Server** (and untick **Agent** if this Mac shouldn't be backed up). During the installation a dialog asks for the role:

| Role | Then | Result |
|---|---|---|
| New fleet – this Mac becomes the active server | fleet name | new fleet CA; the **admin password** is shown in a dialog (write it down, it isn't shown again and isn't in the install log) |
| Standby – this Mac mirrors the active server | pick the fleet bundle (Settings → Fleet bundle on the active server), its passphrase, the active server's address as `host:8444` | standby that replicates every 5 minutes; read-only web UI with the blue banner |
| Take over – this Mac replaces the active server | pick the fleet bundle, its passphrase | this Mac becomes active (epoch + 1); the old server demotes itself and can be shut down |
| Earlier server – start it again (only offered if this Mac has data of a removed server) | – | the earlier server with its kept data runs again |

The address of the active server is its **server API on port 8444**, not the web UI's 8443. If something fails, the dialog shows the error and offers "Try again"; "Skip" finishes the installation without a server. If the bundle can't be read from its folder, move it to `/Users/Shared` and try again. To start a new fleet, standby or takeover on a Mac that still has data of an earlier server, delete that data first: [Skytender Installer](#the-installer-app) does it in one go, in Terminal use `uninstall.sh --server --purge`.

**In Terminal**, or if you skipped the dialogs, `server setup` does the same:

```bash
sudo skytender server setup --name home                 # new fleet; note down the admin password
sudo skytender server setup --import ~/Downloads/fleet.stbundle --standby <server>:8444   # standby
sudo skytender server setup --import ~/Downloads/fleet.stbundle                          # take over
```

Either way it creates the hidden system user **`_skytender`** (alias `skytender`, no login) and the data directory `/Library/Application Support/skytender-server` owned by it, creates the fleet or imports the bundle, and installs and starts the launchd job `de.skytender.server`. The server runs as `_skytender`; the agent on the same Mac keeps running as root. Running `server setup` again on a server that is set up only restarts it.

- **Log:** `/Library/Logs/skytender/server.log`
- **Stop and start:** `sudo launchctl bootout system/de.skytender.server` stops it until the next boot; to keep it off across reboots, run `sudo launchctl disable system/de.skytender.server` first. `sudo skytender server setup` starts it again (and enables it). `skytender server promote` on the command line needs the server stopped; the "Promote" button on the standby's Settings page doesn't.
- **Back to standby:** a server that was active for a while and is now *fenced* becomes a standby again with a fresh bundle from the active server: remove it with its data (Skytender Installer: switch **Server** off and tick **Also delete its data**, or `sudo /usr/local/share/skytender/uninstall.sh --server --purge`), then set it up as a standby as above.
- **Firewall:** if the macOS firewall is on, it must let `/usr/local/bin/skytender` accept incoming connections (System Settings → Network → Firewall → Options), otherwise agents, browsers and the standby can't reach ports 8443 and 8444. With a Developer ID signature, macOS allows it automatically unless that option is turned off.

### Updates on a Mac

Install the new `skytender-<ver>.pkg` the same way. It stops agent and server, replaces the command and starts both again where they are set up; configuration, pairing and server data are kept.

- The choices start where the Mac is: **Agent** is ticked unless the Mac only runs the server, **Server** is ticked and greyed out on a Mac that is a server (it is always updated).
- The package replaces the server's plist in `/Library/LaunchDaemons`, so changes made there are lost. A server turned off with `launchctl disable` stays off.
- A server set up by hand with an earlier package ran as root; the first update creates `_skytender` and hands the data directory and log over to it.
- With a Developer ID signature, Full Disk Access survives the update; otherwise grant it again.

### Removing agent or server from a Mac

In [Skytender Installer](#the-installer-app), switch off **Agent**, **Server** or both:

| Switched off | What goes | What stays |
|---|---|---|
| **Agent** | the agent and its launchd job | configuration, pairing and repo passwords |
| **Server** | the server and its launchd job | fleet CA, database and the user `_skytender` |

With **Also delete its data** ticked, what stays is deleted too; the app asks for an extra confirmation.

Once neither agent nor server is left, the `skytender` command is removed too. Backups in the cloud are never touched. Kept data is picked up again by a later installation (the agent keeps its pairing; for the server, choose "Earlier server").

The same in Terminal:

```bash
sudo /usr/local/share/skytender/uninstall.sh --agent            # only the agent
sudo /usr/local/share/skytender/uninstall.sh --server           # only the server
sudo /usr/local/share/skytender/uninstall.sh                    # both, and the command
sudo /usr/local/share/skytender/uninstall.sh --server --purge   # also delete the server's data
```

> [!CAUTION]
> Deleting data can't be undone. Without the **emergency kit** the agent's backups can no longer be read, and without a **fleet bundle** a deleted server's agents have to be paired again with a new fleet. Delete only when both are stored safely, or when another server carries the fleet.

Afterwards: remove `skytender` from System Settings → Privacy & Security → Full Disk Access, and, if the Mac won't come back, open it in the web UI under Nodes and use "Forget node". That also deletes its repo passwords from the server: download the emergency kit first if you still need its backups. Before removing the **active** server, promote the standby or move the server with a fleet bundle.

## Updates

| System | Update |
|---|---|
| Debian/Ubuntu | `sudo apt install ./skytender_<new>-<rev>_amd64.deb` (restarts agent/server) |
| Arch | `sudo pacman -U skytender-<new>-….pkg.tar.zst` |
| macOS | install the new `.pkg` (restarts agent/server), see [Updates on a Mac](#updates-on-a-mac) |

The server renews certificates itself: agent and server certificates 60 days, the web certificate 30 days before expiry. An alarm is raised only if that hasn't worked out by 30 days before expiry.
