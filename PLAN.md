# Cloud Backup – Project Plan

As of: 2026-11-29 · Working title: **Skytender**

Central, web-based management of restic backups for multiple machines on the LAN (macOS + Linux) to three rclone cloud Targets. Agents on the Nodes are discovered automatically via mDNS; the management server can be moved to another machine and runs redundantly (active/standby).

---

## 1. Requirements

- Plan **what / when / where to** centrally: directory selection per Node, schedules, target cloud, retention.
- Web-based, easy installation (one binary or one package per platform).
- Backup software: **restic**, storage access: **rclone** (pCloud, Internxt, Infomaniak kDrive – already tested).
- Agents on all Nodes; **automatic discovery on the LAN**, including after the server has moved or by a second (redundant) server.
- Backups must keep running even when no server is reachable (laptops on the road, server outage).

## 2. Decisions made

| Topic | Decision |
|---|---|
| Approach | Custom development in **Rust**; restic/rclone as external binaries |
| Repo layout | **One restic repo per Node and Target** (`<remote>:restic/<node-id>`), a separate password per repo |
| Cloud strategy | **Independent backups**: 2 clouds daily, 1 cloud weekly (no `restic copy`) |
| Network | One subnet → mDNS works out of the box; static addresses only as a fallback |
| Redundancy | **Active/standby** with epoch fencing, manual promotion |
| Web UI | Server-rendered (**axum + askama + htmx**), embedded in the binary |
| Alerts | **Email (SMTP)**; standby server and agent as fallback senders |

Alternatives evaluated (rejected): *Arkeep* (server schedules centrally → no autonomy during a server outage, no discovery, no HA, very young), *Backrest* (standalone per Node, multi-host sync experimental, no discovery), *Backrest hybrid* (dependency on Backrest's internal API).

## 3. Environment

| Node type | Count | OS | Notes |
|---|---|---|---|
| MacBook | 3 | macOS | Sleep, leave the LAN; one of them ≈ **1.2 TB** |
| Linux server (standalone) | 1 | Linux | Runs 24/7 → **active management server** |
| Linux server (VM host) | 1 | Linux | Exclude VM images from the backup |
| Linux VMs | 5 | Linux | Separate agent per VM; **bridged networking** into the LAN subnet (no NAT, otherwise no mDNS); one VM hosts the **standby server** |

- Total data ≈ **2 TB**; expected space required per cloud including versions ≈ 2.2–3 TB → fits in every Target (5 / 5 / 6 TB).
- Upload: **500 Mbit/s** → 1.2 TB takes ≈ 5.5 h per cloud in theory. The realistic bottleneck is provider throughput and the MacBook's Wi-Fi → to be measured in phase 0.

## 4. Architecture

```
┌──────────────────────────── LAN (one subnet) ──────────────────────────────┐
│                                                                            │
│  Linux server 1                         VM on Linux server 2               │
│  ┌──────────────────────┐   Replic.     ┌──────────────────────┐           │
│  │ skytender server       │──────────────▶│ skytender server       │           │
│  │ role=active, epoch=N │   (mTLS)      │ role=standby         │           │
│  │ Web UI · API · SQLite│               │ read-only · monitor  │           │
│  └──────────┬───────────┘               └──────────┬───────────┘           │
│             │ mDNS browse _cbackup._tcp            │                       │
│             │ HTTPS + mTLS (fleet CA)              │ (read-only)           │
│     ┌───────┴───────┬───────────────┬──────────────┴──┐                    │
│  ┌──▼─────┐     ┌───▼────┐     ┌────▼───┐         ┌───▼────┐               │
│  │ Agent  │     │ Agent  │     │ Agent  │   ...   │ Agent  │  (10 Nodes)   │
│  │ macOS  │     │ Linux  │     │ VM 1   │         │ VM 5   │               │
│  └──┬─────┘     └───┬────┘     └────┬───┘         └───┬────┘               │
└─────┼───────────────┼───────────────┼─────────────────┼────────────────────┘
      └──── restic ───┴──── rclone ───┴─────────────────┘
                 │                │                │
              pCloud           kDrive          Internxt
```

### Core principles

1. **Agents are autonomous.** They keep their configuration locally, have their own scheduler and run backups without a server. The server is purely a control plane.
2. **The server pulls, the agent buffers.** The server discovers agents via mDNS and polls their status/events (pull). If no server is reachable (laptop on the road), the agent buffers its events locally.
3. **Trust comes from a fleet CA**, not from individual servers. The agents accept any server holding a certificate from the fleet CA → migration and standby without re-pairing.
4. **Configuration is versioned** (`rev`) and **fenced** (`epoch`). Agents only accept newer revisions from the highest epoch they know.
5. **Disaster recovery possible without Skytender.** Repos are standard restic repos; passwords and rclone configs are additionally stored in the emergency kit.

## 5. Agent

### Responsibilities
- mDNS announcement, mTLS API for the server
- Local configuration (Sources, Targets, Plans, secrets) + local state (SQLite): job history, event buffer, last successes per Plan
- Scheduler, job runner (restic as a child process with `--json`), parsing progress/results
- Maintenance: `forget --prune`, `check`, automatic `unlock` of its own stale locks
- Platform integration: power, sleep, network

### Scheduler
Two schedule types:
- **Cron** (fixed time, e.g. `0 1 * * *`) – for stationary servers/VMs.
- **Opportunistic** ("at least every X h, within window Y") – for laptops: runs as soon as the last success is older than X h and all conditions are met.

Rules:
- **Catch-up:** Missed runs are caught up **once** (after boot/wake), not several times.
- **Concurrency:** at most one restic process per repo; per Node at most 1 job at a time by default (configurable).
- **Staggering:** Targets are served at staggered times (e.g. cloud A 01:00, cloud B 03:00).

### Laptop behavior (macOS)
- Conditions per Plan: *AC power only*, *min. battery level*, *no earlier than N min after wake*.
- While a backup runs on AC power: **power assertion** (IOPMAssertion, like `caffeinate`) to prevent sleep.
- Bandwidth profiles: e.g. unlimited at night, throttled during the day (`restic --limit-upload`).
- Outside the LAN, backups continue directly to the cloud; events are delivered later.
- **Initial backup** (especially the 1.2 TB MacBook): Targets one after another (A → B → C); aborted runs count as "will resume" rather than as errors (restic largely skips data that has already been uploaded). Dedicated UI status "Initial backup".

### Platform
| | macOS | Linux |
|---|---|---|
| Service | launchd daemon (`/Library/LaunchDaemons`), root | systemd unit, root |
| Permissions | **Full Disk Access** for the agent binary; restic inherits it (confirmed in phase 0) | – |
| Secrets | Keychain (`keyring`) | `/etc/skytender/secrets`, 0600 root |
| Sleep/wake | IOKit notifications | logind `PrepareForSleep` (zbus) |
| Power | IOKit Power Sources | `/sys/class/power_supply` |
| Default excludes | `~/Library/Caches`, `.Trash`, Time Machine snapshots … | `/proc`, `/sys`, `/tmp`, VM images on the host … |

Optional later: consistent snapshots (APFS local snapshot, LVM/btrfs), pre/post hooks for DB dumps.

### Invoking restic/rclone
```
RESTIC_PASSWORD_FILE=/…/secrets/pcloud.password  RCLONE_CONFIG=/…/skytender/rclone.conf \
restic -r rclone:pcloud:restic/<node-id> \
       -o rclone.program=/…/rclone -o rclone.connections=16 \
       backup --json --exclude-file … <paths>
```
- Secrets only in the child process's environment, never on the command line.
- On startup the agent checks the restic/rclone versions and reports them; the server warns about mismatches.

## 6. Management server

- **Web UI** (axum + askama + htmx), HTTPS, local admin login (argon2; TOTP later).
- Pages: Dashboard · Nodes (waiting / paired) · Sources · Targets · Plans · Jobs & history · Snapshots & Restore · Settings (SMTP, retention defaults, server/standby, fleet export, emergency kit).
- **DB:** SQLite (sqlx). The server also backs up its own DB to the cloud with restic.
- **Discovery loop:** mDNS browse on `_cbackup._tcp`, polling all paired agents every 60 s (and immediately on a new announcement).
- **Config push:** On a change, the affected agents receive the new configuration (`rev`, `epoch`, signed via the mTLS identity).
- **Monitoring:** Overdue backups, errors, fill level per Target (`rclone about`, where supported).

### Agent API (HTTPS, mTLS, JSON)
| Method | Path | Purpose |
|---|---|---|
| GET | `/v1/info` | Node ID, version, OS, pairing status (also reachable when unpaired) |
| POST | `/v1/pair` | Pairing (CSR exchange, see 7) |
| GET | `/v1/status` | current jobs, last successes, versions, rev/epoch |
| PUT | `/v1/config` | new configuration (active server only, rev/epoch check) |
| GET | `/v1/events?since=` | buffered events |
| POST | `/v1/jobs/{id}/run` | start a job immediately |
| GET | `/v1/snapshots?repo=` | Snapshot list / file tree |
| POST | `/v1/restore` | Restore on the Node |

Server ↔ server: `GET /v1/replica/snapshot` (DB snapshot for the standby).

## 7. Discovery & pairing

**mDNS service** `_cbackup._tcp.local.`, instance name = Node ID, port 7443. TXT records:

| Key | Contents |
|---|---|
| `id` | Node UUID |
| `v` | agent version |
| `os` | `macos` / `linux` |
| `fleet` | short fingerprint of the fleet CA, or `unpaired` |

**Pairing procedure:**
1. Installation: `skytender agent init` generates the Node ID + key and displays a **pairing code** (8 characters).
2. The agent announces itself via mDNS with `fleet=unpaired`; the server shows it in the UI as "awaiting approval".
3. The admin enters the pairing code in the UI. Both sides use it to perform a **SPAKE2** exchange and confirm both certificate fingerprints via HMAC (protection against foreign servers/agents on the LAN; offline guessing of the code is impossible).
4. The agent sends a CSR → the server signs it with the fleet CA → the agent stores its own certificate + the CA certificate.
5. From then on: mTLS in both directions. The agent accepts any server with a fleet CA certificate and the role `server`.

**Discovery by another server:** A server that holds the fleet CA sees agents with a matching `fleet` fingerprint and can talk to them right away – without re-pairing.

## 8. Security & secrets

- **Fleet CA** (rcgen, Ed25519/ECDSA P-256): root key only on servers; agent certificates with a lifetime of e.g. 1 year and automatic renewal by the server.
- **restic passwords:** generated by the server per repo (32 random bytes), encrypted in the DB (age, master key).
- **rclone remotes:** managed centrally on the server, distributed to the agents encrypted. The agent keeps a **local, writable** `rclone.conf` (OAuth token refresh by rclone) – the server only overwrites tokens on a deliberate change.
- **Emergency kit:** export of all repo passwords + rclone configs (passphrase-protected) for **offline storage** (password manager/paper). Without this kit, disaster recovery is impossible.
- Web UI over HTTPS only; agent API over mTLS only (except `/v1/info` and `/v1/pair`).

## 9. Server migration & standby

### Migration
1. Old server: **export the Fleet bundle** (CA key + DB, passphrase-protected).
2. New server: `skytender server import <bundle>` → starts, browses mDNS, finds all agents with a matching fleet fingerprint → manageable right away.
3. **Without the DB (CA key only):** The server "adopts" the agents – each reports its configuration, `rev`, `epoch` and job summary; the DB is rebuilt from that.

### Active/standby
- The standby gets its own server certificate from the fleet CA with the role `standby`.
- **Replication:** Every 5 min the standby fetches a DB snapshot (`VACUUM INTO`) from the active server via the server API (port 8444, mTLS with a fleet certificate required).
- **Monitoring:** The standby polls agents read-only and **sends an email alert** when the active server is unreachable or backups are overdue.
- **Promotion** (manual, UI/CLI): The standby becomes active and increments the `epoch`. Agents remember the highest epoch they have seen and **reject configurations from a lower epoch** → no split brain when the old active server comes back (it detects the higher epoch and demotes itself to standby).

## 10. Data model

```
Node        (id, hostname, os, agent_version, fleet_status, last_seen, tags)
Source      (id, node_id, name, paths[], excludes[], one_file_system)
Target      (id, name, rclone_remote, base_path, quota_bytes)
Repo        (id, node_id, target_id, path, password_ref, initialized_at)
Plan        (id, source_id, target_id, schedule{type, cron|interval+window},
             conditions{ac_only, min_battery, wake_delay}, bw_profile_id,
             retention{daily, weekly, monthly, yearly}, enabled)
Maintenance (id, repo_id, forget_prune_schedule, check_schedule, read_data_subset)
Job         (id, plan_id|maint_id, node_id, started, finished, status,
             bytes_added, files_new, snapshot_id, error)
Alert       (id, kind, node_id, plan_id, raised_at, cleared_at, notified)
Fleet       (ca_cert, ca_key_enc, epoch, config_rev)
```

## 11. Backup strategy (defaults)

| | Cloud A | Cloud B | Cloud C |
|---|---|---|---|
| Frequency | daily 01:00 / laptops: every 24 h | daily 03:00 / laptops: every 24 h | weekly (Sun) / laptops: every 7 d |
| Assignment | decide after the throughput test in phase 0 | | |

- **Retention:** `--keep-daily 7 --keep-weekly 4 --keep-monthly 12 --keep-yearly 3` (can be changed per Plan).
- **Maintenance per repo** (schedules set on the Target, implemented in phase 3): `forget` per Plan + `prune` Sundays 05:00; `check` Wednesdays 06:00; `check --read-data-subset=5%` on the 1st of the month at 07:00.
- **Restore test** (later): quarterly automatic spot-check restore into a temp directory with hash comparison.

## 12. Alerts (email)

| Event | Default threshold |
|---|---|
| Job failed | after 2 failed attempts in a row |
| Backup overdue | daily: > 36 h · laptops: > 72 h · weekly: > 9 d |
| `check` failed | immediately |
| Target fill level | > 80 % |
| Node not seen | > 7 d |
| Active server unreachable | > 15 min (sender: standby) |
| Certificate expiring | < 30 d |

- Optional weekly status report by mail.
- **Agent fallback:** If an agent hasn't reached a server for > 24 h and a backup keeps failing, it sends a mail itself (the SMTP config is distributed as a secret).

## 13. Tech stack (Rust)

| Purpose | Crate |
|---|---|
| Async / HTTP | `tokio`, `axum`, `tower-http`, `reqwest` (rustls) |
| TLS / PKI | `rustls`, `tokio-rustls`, `rcgen`, `x509-parser` |
| mDNS | `mdns-sd` |
| UI | `askama` + htmx (statically embedded, `rust-embed`) |
| DB | `sqlx` (SQLite) |
| Serialization | `serde`, `serde_json`, `toml` |
| Schedules / time | `croner` or `cron`, `jiff` |
| Secrets / crypto | `age`, `argon2`, `keyring` (macOS) |
| Mail | `lettre` |
| Platform | `io-kit-sys`/`core-foundation` (macOS), `zbus` (Linux/logind) |
| CLI / logging | `clap`, `tracing` |

### Project structure
```
skytender/
├── Cargo.toml                 # workspace
├── crates/
│   ├── skytender-proto/         # API types, versioning
│   ├── skytender-pki/           # fleet CA, CSR, pairing HMAC
│   ├── skytender-agent/         # scheduler, runner, platform (macos/, linux/)
│   ├── skytender-server/        # web UI, API, DB, discovery, alerts, replication
│   └── skytender/               # binary: `skytender agent|server|ctl`
└── packaging/                 # launchd plist, systemd units, Homebrew formula, .deb
```

## 14. Phases

| Phase | Status |
|---|---|
| 0 – Spike | ✅ done ([results](spike/SPIKE-RESULTS.md)) |
| 1 – Agent MVP | ✅ done ([results](docs/PHASE1-AGENT.md)) |
| 2 – Server MVP | ✅ done ([results](docs/PHASE2-SERVER.md)) |
| 3 – Maintenance & Restore | ✅ done ([results](docs/PHASE3-MAINTENANCE.md)) |
| 4 – Migration & standby | ✅ done ([results](docs/PHASE4-HA.md)) |
| 5 – Packaging & rollout | ✅ packages and guide finished ([results](docs/PHASE5-PACKAGING.md)); rollout to the real machines per [docs/ROLLOUT.md](docs/ROLLOUT.md) |

| Phase | Contents | Acceptance |
|---|---|---|
| **0 – Spike** | mDNS announce/browse on macOS, Linux, bridged VM · fleet CA + mTLS handshake · restic/rclone throughput test against all 3 clouds (100 GB sample, wired LAN and Wi-Fi) · Full Disk Access with launchd daemon + restic child | Measurements per cloud; decision on which cloud is weekly; FDA behavior clarified |
| **1 – Agent MVP** | local config (TOML), scheduler (cron + opportunistic, catch-up), runner with JSON parsing, local SQLite, event buffer, laptop conditions, power assertion, `skytender agent run-now` | One Node backs up autonomously on schedule to all 3 Targets |
| **2 – Server MVP** | discovery, pairing, UI for Nodes/Sources/Targets/Plans, config push with rev/epoch, status pull, Dashboard, SMTP alerts | All Nodes scheduled and monitored centrally |
| **3 – Maintenance & Restore** | forget/prune/check jobs, Snapshot browser, Restore on the Node | Restore of a file/directory via the UI |
| **4 – Migration & standby** | Fleet bundle export/import, adoption, replication, promotion with epoch fencing, standby monitoring, agent mail fallback, emergency kit | Server migration and failover rehearsed without re-pairing |
| **5 – Packaging & rollout** | Homebrew/pkg, .deb, install scripts, certificate renewal | Rollout: Linux server → VMs → MacBooks (1.2 TB MacBook last, initial backup staggered) |

## 15. Test plan

- **Unit:** scheduler (cron, interval window, catch-up, conditions), retention mapping, rev/epoch fencing, pairing HMAC, certificate validation.
- **Integration:** restic against an rclone `local` remote (no cloud costs), parsing of restic's JSON output, config push/status pull between a real server and agent.
- **End-to-end:** test environment of several Linux VMs + one MacBook; discovery, pairing, backup, Restore.
- **Failure scenarios:** stop the server during a backup · put a laptop to sleep mid-backup · network outage · expired OAuth token · full storage · stale restic lock · promotion with a returning old server.
- **Restore drill:** disaster recovery using only the emergency kit + standard restic/rclone on a fresh machine.

## 16. Risks

| Risk | Mitigation |
|---|---|
| OAuth token refresh: the same token on several agents can invalidate each other | separate tokens/app passwords per agent where the provider allows it; verify in the spike |
| Internxt/kDrive backend: throughput/stability unknown | throughput test in phase 0; the slowest Target gets the weekly schedule |
| macOS TCC (Full Disk Access) | resolved: inheritance by restic works; Developer ID signature for a stable grant, installation guide with an FDA step |
| VMs behind NAT → no mDNS | bridged networking; static address list as a fallback |
| 1.2 TB initial backup over Wi-Fi | cable/night window, staggered, resumable |
| Stale restic locks after sleep | automatic `unlock` of its own locks older than X min |
| Loss of the repo passwords | emergency kit offline, server DB backup |

## 17. Open items

Results of phase 0: [spike/SPIKE-RESULTS.md](spike/SPIKE-RESULTS.md) · Phase 1: [docs/PHASE1-AGENT.md](docs/PHASE1-AGENT.md) · Phase 2: [docs/PHASE2-SERVER.md](docs/PHASE2-SERVER.md) · Phase 3: [docs/PHASE3-MAINTENANCE.md](docs/PHASE3-MAINTENANCE.md) · Phase 4: [docs/PHASE4-HA.md](docs/PHASE4-HA.md) · Phase 5: [docs/PHASE5-PACKAGING.md](docs/PHASE5-PACKAGING.md) · Rollout: [docs/ROLLOUT.md](docs/ROLLOUT.md)

- Phase 4: Restoring to a different Node is still missing from the UI (passwords are now stored encrypted on the server). Promotion deliberately remains manual.

- Phase 3: Restoring to a different Node needs the repo password there; that comes with the emergency kit in phase 4.

- Phase 2: The rclone remotes stay local on each Node (decision of Nov 29). The repo passwords are still generated by the Node; the server is to collect them with the emergency kit in phase 4.

- Phase 1: A real sleep/wake test on a MacBook is still pending. For phase 2, also show upload progress, because restic's `percent_done` only measures reading.

- Confirm or change the working title "skytender".
- Cloud A/B/C assignment: the proposal from phase 0 is pCloud + Internxt daily, kDrive weekly. Still to be confirmed.
- macOS Full Disk Access: ✅ restic inherits the grant from the daemon. Remove the test daemon with `sudo spike/fda-test.sh uninstall`.
- The Internxt token expires on 2026-12-06: check whether rclone logs in again by itself without a new 2FA code.
- kDrive refresh token: use a separate token per agent.
- Confirm the retention defaults.
- Concrete directory selection per Node (to be maintained in the UI later).
