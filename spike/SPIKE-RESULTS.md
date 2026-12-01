# Phase 0 – Spike Results

As of: 2026-11-29 · Test systems: MacBook "laptop" (macOS 27.2, arm64, 2.5 GbE wired) and "server1" (EndeavourOS/Arch, x86_64, LAN + Wi-Fi + Docker)
Tools: restic 0.20.0, rclone 1.76.0, Rust 1.98 (Mac) / 1.100 (server1)

Spike code: [`cbspike/src/main.rs`](cbspike/src/main.rs) (a single binary: `announce`, `browse`, `ca-init`, `csr`, `sign`, `agent-serve`, `server-call`, `spawn`)

## Summary

| Checkpoint | Result |
|---|---|
| mDNS discovery Mac ↔ Linux | ✅ works in both directions, resolves in < 1 s, coexists with Avahi and mDNSResponder |
| Fleet CA + mTLS | ✅ all 5 scenarios as expected (incl. standby without re-pairing, foreign CA rejected) |
| restic via rclone, all 3 clouds | ✅ backup and restore successful; throughput varies widely (see below) |
| rclone credentials | ⚠️ kDrive (OAuth with refresh token) and Internxt (session token, 7 days, 2FA) need special handling |
| macOS Full Disk Access | ✅ restic inherits Full Disk Access from the launchd daemon (see 6) |

## 1. mDNS discovery (`mdns-sd` 0.22)

- `_cbackup._tcp.local.` with TXT `id`, `v`, `os`, `fleet` resolves on both systems in **~0.4–0.8 s**; `avahi-browse` also sees the Rust announcements → interop with Avahi is fine, no conflict on port 5353.
- **Finding:** without filtering, the agent announces on *all* interfaces: `docker0` (172.17.0.1), `veth*`, loopback and numerous IPv6 addresses (ULA + link-local). On the VM host this would also affect `virbr*`/`br-*`.
- **Solution (implemented in the spike, `--lan-only`):** disable IPv6 and exclude virtual interfaces by prefix (`lo, docker, veth, br-, virbr, vnet, tap, tun, utun, wg, zt, tailscale, bridge, awdl, llw, anpi, ap1`). Result: only `192.0.2.10` and `192.168.1.109` remain.
- **Finding:** server1 is connected via both LAN *and* Wi-Fi on the same subnet → two addresses per node. The server must keep several addresses per node and use the first reachable one (the TLS identity isn't tied to the IP, see 2).
- Resolve events arrive multiple times (per interface/address update) → deduplicate by `id` in the server.

**Consequence for the plan:** add an interface filter (configurable, with sensible defaults) and multiple addresses per node in phases 1/2.

## 2. Fleet CA and mTLS (`rcgen` 0.14, `rustls` 0.23 with `ring`)

Flow as in the plan: the agent generates its key + CSR **locally on server1** (the key never leaves the node), only the CSR goes to the server; the CA sets the identity and role itself (fields from the CSR are replaced).

- TLS identity: DNS SAN `<node-id>.node.cbackup` (independent of IP/hostname), role as URI SAN `urn:cbackup:role:{agent|server|standby}`.

| # | Client | Expected | Result |
|---|---|---|---|
| 1 | Server A (CA1, role=server) | access | ✅ accepted |
| 2 | Server B (CA1, role=standby), **never connected to the agent before** | access without re-pairing | ✅ accepted |
| 3 | Server X (foreign CA2, but knows the CA1 certificate) | rejection | ✅ handshake rejected (`BadSignature`) |
| 4 | Valid certificate from CA1, but role=agent | rejection | ✅ rejected at the application level ("role not allowed") |
| 5 | Server A expects the wrong node ID | rejection | ✅ client aborts (certificate doesn't match the name) |

**Consequence:** the core assumption for moving and standby is confirmed – trust is anchored in the fleet CA, not in a server. Later, move the role check into a dedicated `ClientCertVerifier` so that wrong roles fail during the handshake itself. Using `ring` as the crypto provider avoids the CMake/C build of `aws-lc-rs` (builds on Arch and macOS without extra tools).

## 3. Throughput restic → rclone → cloud

Test data: random, incompressible files of 100 MB each, repo `<remote>:cbackup-spike/repo`, MacBook on 2.5 GbE wired, internet upload 500 Mbit/s. Times include restic startup; restore into a local directory.

| Cloud | Data | rclone connections | Backup (upload) | Restore (download) | Errors/retries |
|---|---|---|---|---|---|
| pCloud | 4 GB | 8 | 89 s · **~359 Mbit/s** | 39 s · **~820 Mbit/s** | none |
| kDrive | 4 GB | 8 | 720 s · **~44 Mbit/s** | 67 s · ~477 Mbit/s | 18 rclone errors (400/502), resolved by restic retries |
| Internxt | 4 GB | 8 | 273 s · ~117 Mbit/s | 379 s · **~84 Mbit/s** | none |

Tuning runs with fresh data (2–2.3 GB per run):

| Cloud | Connections | Backup (upload) | Restore (download) | Errors/retries |
|---|---|---|---|---|
| kDrive | 4 | 192 s · ~83 Mbit/s | 50 s · ~320 Mbit/s | occasional retries |
| kDrive | 16 | 139 s · **~120 Mbit/s** | 30 s · ~560 Mbit/s | occasional retries |
| Internxt | 16 | 125 s · **~140 Mbit/s** | 42 s · **~419 Mbit/s** | none |
| pCloud | 16 | 46 s · **~400 Mbit/s** | 28 s · ~657 Mbit/s | none |

**Assessment:**
- **pCloud** is the fastest and most stable, and comes close to saturating the 500 Mbit/s line.
- **Internxt** benefits significantly from more connections. With 8 connections, restore in particular was slow (84 Mbit/s); with 16 it reached 419 Mbit/s.
- **kDrive** fluctuates heavily (44–120 Mbit/s upload) and intermittently responds with 400/500/502 under load. restic handles this with retries, but kDrive is the least predictable target.
- Starting value for the agent: `-o rclone.connections=16`, configurable per target.

### Extrapolated initial backup (1.2 TB MacBook, 16 connections)

| Cloud | At the measured rate |
|---|---|
| pCloud | ~7 h |
| Internxt | ~19 h |
| kDrive | ~22 h (at 120 Mbit/s) to ~61 h (at 44 Mbit/s) |

### Recommended assignment

| Frequency | Cloud | Rationale |
|---|---|---|
| daily | **pCloud** | fastest and most stable upload |
| daily | **Internxt** | stable, fast enough with 16 connections |
| weekly | **kDrive** | slowest and most erratic upload, server errors under load; at 6 TB the largest storage, well suited for long retention |

One caveat: this is **a single measurement on a Sunday afternoon**. The values vary with the time of day. The agent should log the throughput of each run so that the assignment can be reviewed later with real data.

## 4. rclone credentials (only field names/expiry times checked, no values)

| Remote | Auth type | Expiry | Assessment |
|---|---|---|---|
| pCloud | OAuth token | **does not expire** | ✅ harmless, can be distributed to multiple agents |
| kDrive | OAuth with **refresh token**, access token ~2 h | rclone renews automatically and writes back the `rclone.conf` | ⚠️ sharing the same refresh token across multiple agents is risky if kDrive rotates refresh tokens. **A separate token per agent** (`rclone config reconnect kdrive:` per node) or a central token service. |
| Internxt | email + password + mnemonic + **2FA code** + session token | token expires on **2026-12-06** (7 days) | ⚠️ unclear whether rclone can log in again after expiry without a new 2FA code. **Check on Dec 6**; if needed, a dedicated backup account without 2FA or a regular `reconnect`. |

**Consequence:** the agent must keep the `rclone.conf` writable (token refresh) and detect and report auth errors as a separate alarm class ("re-authentication required").

## 5. restic JSON output

`restic backup --json` emits status lines (`message_type: status`, `percent_done`, `bytes_done`, `seconds_remaining`, `current_files`) and a final summary line (`message_type: summary`, `data_added`, `files_new`, `snapshot_id`, `total_duration`). That's enough for the progress display and job history in the agent. restic's retry messages and errors from rclone appear on **stderr** and need to be logged or counted separately.

## 6. macOS Full Disk Access

**Result (2026-11-29, tested by the user):** ✅ the permission is inherited. The LaunchDaemon `de.cbackup.spike.fda` (root) launches `cbspike spawn`, which in turn launches restic. With Full Disk Access granted to `/usr/local/libexec/cbspike`, restic read `~/Library/Safari` completely: 871 files, 113 MiB, exit 0. The previous run without the permission had produced a snapshot without those files.

**Consequence:** it's enough to grant Full Disk Access to the agent binary (`/usr/local/bin/cbackup`). restic itself doesn't need an entry. Because the permission is tied to the code hash, production needs a Developer ID signature (phase 5). Otherwise the permission has to be granted again after every update.

### Original test description

The agent runs as a launchd daemon as root and launches restic as a child process. The question to settle is whether the permission granted to the agent binary is **inherited** by restic.

The cargo binary is only **ad-hoc signed** (`flags=adhoc,linker-signed`). Every recompilation changes the code hash, and macOS may then discard the permission. Production needs a Developer ID signature (and possibly notarization). For development this means: grant the permission again after every build.

Test procedure (manual, requires `sudo`):

```bash
cd spike
sudo ./fda-test.sh install     # binary to /usr/local/libexec, create LaunchDaemon
sudo ./fda-test.sh run         # expected: NO access to ~/Library/Safari
# System Settings → Privacy & Security → Full Disk Access → "+"
#   → ⌘⇧G → add /usr/local/libexec/cbspike and enable it
sudo ./fda-test.sh run         # expected: access OK if restic inherits the permission
sudo ./fda-test.sh uninstall
```

## 7. Cleanup

- Test repos in the clouds: `pcloud:cbackup-spike` (6.2 GiB), `kdrive:cbackup-spike` (7.9 GiB), `internxt:cbackup-spike` (6.1 GiB). **Deleted with `rclone purge` on 2026-11-29 after confirmation.** Depending on the provider, the files may still be in the cloud's trash.
- Note for scripts: in zsh, `"$r:cbackup-spike"` is interpreted as the modifier `:c` (→ local path instead of remote). Always write `"${r}:path"`. That explains the earlier "directory not found" from `rclone size`.
- On server1: `~/cbackup-spike` (source code, build, test PKI) and the `rust` package installed via pacman.
- Locally: test data in the scratchpad. It is removed automatically.
