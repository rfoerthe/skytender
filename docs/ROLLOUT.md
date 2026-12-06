# Rollout

Order per the plan: **Linux server → VM host and VMs → MacBooks**, with the 1.2 TB MacBook last and with a staggered initial backup. Each step can be verified on its own before the next one begins.

## 0. Preparation (one-time)

**Build the packages** (source tree, see [packaging/README.md](../packaging/README.md)). On the Mac, `./build-all.sh` builds them all at once; individually:

| Target | Command | Result |
|---|---|---|
| Debian/Ubuntu | `packaging/debian/build-local.sh` (amd64 and arm64, also builds the static binary; Linux with musl-gcc or macOS with zig + cargo-zigbuild), or both architectures in the Lima VM `debian`: `packaging/debian/build-lima.sh` | `dist/skytender_<ver>-1_<arch>.deb` |
| Arch/EndeavourOS | `packaging/arch/build.sh` on Arch, on the Mac `packaging/arch/build-lima.sh` (Lima VM, x86_64 + aarch64) | `dist/skytender-<ver>-1-<arch>.pkg.tar.zst` |
| macOS | `SKYTENDER_SIGN_APP="Developer ID Application: …" SKYTENDER_NOTARY_PROFILE=… packaging/macos/build-pkg.sh` | `dist/skytender-<ver>.pkg` (universal) |

**restic ≥ 0.17 and rclone with Internxt support on every node.** Skytender aborts with an older restic, and the server reports it as an alarm.

| System | restic | rclone |
|---|---|---|
| Arch/EndeavourOS | `pacman -S restic rclone` (up to date) | same |
| Debian 12 / Ubuntu 24.04 | package version too old (0.14/0.16) → official binary from github.com/restic/restic/releases (`restic_<ver>_linux_amd64.bz2`, verify the checksum) to `/usr/local/bin/restic` | package version too old for Internxt → official `.deb` from rclone.org/downloads |
| macOS | `brew install restic rclone` | same |

**Network:** one subnet, mDNS (UDP 5353) allowed. Required inbound ports:
- on every node **7443/tcp** (agent API)
- on servers **8443/tcp** (web UI) and **8444/tcp** (standby replication)

VMs need *bridged networking*, not NAT.

**Cloud assignment** (phase 0): pCloud and Internxt daily, kDrive weekly, `connections = 16`.

## 1. Linux server (active server + agent)

```bash
sudo apt install ./skytender_<ver>-1_amd64.deb          # or: sudo pacman -U skytender-<ver>-1-x86_64.pkg.tar.zst
# The package sets up and starts the agent; the pairing code is in the output
sudo -u skytender skytender server init --name home      # fleet CA; note down the admin password
sudo systemctl enable --now skytender-server
```

1. Open the **web UI** at `https://<server>:8443` and log in. To get rid of the certificate warning, download `/ca.pem` and mark it as trusted in the browser or keychain.
2. Enter the SMTP details under **Settings → SMTP** and send a test email. The SMTP server must be reachable from all nodes, because in an emergency the agents send email themselves.
3. **Upload the rclone configuration:** Targets → rclone configuration → upload your own `rclone.conf` (path: `rclone config file`). The server distributes it to all nodes, where it's stored as `/var/lib/skytender/rclone.conf` or `/Library/Application Support/skytender/state/rclone.conf` (0600). Without an upload, the local configuration still applies (`sudo rclone config` or `/etc/skytender/rclone.conf`). The server renews **kDrive** tokens (and those of other OAuth remotes with refresh tokens) itself and only hands the nodes the currently valid access token – no `rclone config reconnect` per node. So that the server doesn't compete with your own machine for the same token, get a separate one for it: run `rclone authorize "kdrive"` and paste the output under Targets → rclone configuration → "Insert a new token". The server needs rclone and internet access for this.
4. Create the **targets** (Targets → Add target); the remote dropdown lists the remotes of the uploaded `rclone.conf`:

   | Name | Remote | Base path | Parallel rclone connections |
   |---|---|---|---|
   | pcloud | pcloud | restic | 16 |
   | internxt | internxt | restic | 16 |
   | kdrive | kdrive | restic | 16 |

   The form shows the repository each node gets, e.g. `rclone:pcloud:restic/<node ID>`. The maintenance times (Sun 05:00 cleanup, Wed 06:00 check, 1st of the month data check) can stay as they are.
5. **Pair the server's own agent** (Dashboard → "Awaiting approval" → code), then create a source and plans, e.g.:
   - Source `system`: `/etc`, `/root`, `/home`, `/srv`, "one file system"
   - `system-pcloud` cron `0 1 * * *`, `system-internxt` cron `0 3 * * *`, `system-kdrive` cron `0 4 * * 0`
6. Kick off the first runs with **"Back up now"** and check them in the history: upload, Mbit/s, retries.
7. Download the **fleet bundle and emergency kit** (Settings) and store them offline.

## 2. VM host and VMs

Install the package on each system (Debian/Ubuntu `.deb`, Arch `.pkg.tar.zst`), set up rclone for root, then pair in the UI.

- **VM host:** exclude VM images. `/var/lib/libvirt/images` is already excluded by default; add your own image paths as excludes.
- **VMs:** stagger the start times (e.g. 01:00, 01:15, 01:30 …) so that ten nodes don't share the 500 Mbit/s at the same time. For small VMs, don't change `connections` on the target; just leave `max_parallel_jobs = 1` per node. restic and rclone with 16 connections need about 0.5 GB of RAM.
- **Standby on a VM:** install the package, then:

  ```bash
  sudo -u skytender skytender server import-bundle /path/fleet.stbundle --standby <server>:8444
  sudo systemctl enable --now skytender-server
  ```

  The standby UI shows the blue standby banner. If the server goes down: standby → Settings → Promotion.

## 3. MacBooks (the 1.2 TB MacBook last)

```bash
brew install restic rclone
sudo installer -pkg skytender-<ver>.pkg -target /       # the pairing code is in the output
```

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

## Updates

| System | Update |
|---|---|
| Debian/Ubuntu | `sudo apt install ./skytender_<new>-<rev>_amd64.deb` (restarts agent/server) |
| Arch | `sudo pacman -U skytender-<new>-….pkg.tar.zst` |
| macOS | install the new `.pkg`; with a Developer ID signature, Full Disk Access is preserved, otherwise grant it again |

The server renews certificates itself: agent and server certificates 60 days, the web certificate 30 days before expiry. An alarm is raised only if that hasn't worked out by 30 days before expiry.
