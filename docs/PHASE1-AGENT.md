# Phase 1 – Agent MVP

As of: 2026-11-29 · Acceptance criterion: **a node backs up autonomously on schedule to all 3 targets** → see [Tests](#tests)

## What was built

```
Cargo.toml                    Workspace
crates/skytender-proto/         Configuration schema, events, status (later also used by the server)
crates/skytender-agent/         config · schedule · restic · job · store · daemon · control · platform
crates/skytender/               Binary `skytender agent …`
packaging/                    systemd unit, launchd plist, installation guide
```

| Component | Implementation |
|---|---|
| Configuration | TOML (`/etc/skytender/agent.toml` or `/Library/Application Support/skytender/agent.toml`), `deny_unknown_fields`, all errors reported at once, `rev`/`epoch` prepared for phases 2/4. `skytender agent init` generates the node ID and a template |
| Schedules | **Cron** (local time) with missed runs caught up once; **opportunistic** `every` + `window` (may span midnight); new plans don't catch up on the past |
| Retries | after `retry_delay` (30 min); cron plans at most `max_retries` (3) per scheduled run, interrupted runs always; manual runs don't trigger retries |
| Laptop conditions | `ac_only`, `min_battery`, `wake_delay` – postpone the run without using up a scheduled slot. The status shows the reason ("Wake delay, 2 min left") |
| Sleep | detected via the jump between the wall clock and the monotonic clock (which stands still during sleep) → `awake_since`, event `woke` |
| Keeping awake | macOS: `caffeinate -i -s -w <restic-pid>` for every restic job (`-i`: no idle sleep, on battery too; `-s`: no system sleep, only effective on AC power) |
| Power status | macOS `pmset -g batt`, Linux `/sys/class/power_supply` (peripheral batteries such as mice are ignored; no battery = mains) |
| Runner | `restic backup --json`, progress every 5 s, summary → job history; JSON errors counted per file; `retrying` lines counted (provider stability, e.g. kDrive) |
| Repo management | Repo `rclone:<remote>:<base_path>/<node-id>`; on the first run, generate a password (32 bytes, file 0600) + `restic init`; if a repo already exists there, **nothing is overwritten** (clear error message); exit 10 → init, exit 11 → `unlock` (stale locks only), one attempt each |
| Status mapping | Exit 0 = success, 3 = warning (snapshot created, files unreadable), 130/abort = interrupted ("initial backup will resume"), otherwise failed with a readable cause |
| Excludes | OS defaults (caches, trash, `/proc` …), plan excludes, `--exclude-caches`; the state and secrets directories are **never** backed up |
| Bandwidth | rules per plan with an optional time-of-day window → `--limit-upload/--limit-download` |
| Concurrency | at most `max_parallel_jobs` (1) per node, at most one restic per repo; plans due at the same time run one after another |
| State | SQLite (WAL): `jobs`, `plan_state`, `events` (sequence number for `GET /v1/events?since=` in phase 2; 90 days/50,000 entries) |
| Control | Unix socket 0600 in the state directory; only one instance per state directory; `status`/`reload` work even with a broken configuration file |
| Shutdown | SIGTERM → SIGINT to restic, wait up to 30 s, then SIGKILL; jobs that were running during a crash are marked `interrupted` on startup |
| Reload | `skytender agent reload` or SIGHUP; an invalid configuration is rejected (event `config_rejected`) and the old one stays active |

Commands: see [packaging/README.md](../packaging/README.md#usage).

### Example configuration (laptop)

```toml
node_id = "…"            # from `skytender agent init`
node_name = "laptop"     # also restic --host (macOS hostnames change depending on the network)

[[target]]
name = "pcloud"
remote = "pcloud"        # Repo: rclone:pcloud:restic/<node_id>

[[source]]
name = "home"
paths = ["/Users/me"]
excludes = ["**/node_modules"]

[[plan]]
name = "home-pcloud"
source = "home"
target = "pcloud"
schedule = { every = "24h", window = "08:00-23:00" }
conditions = { ac_only = true, wake_delay = "10m" }
bandwidth = [{ window = "08:00-22:00", upload_kib = 20000 }]
```

## Tests

### Unit tests (34)

Schedules (new plan, scheduled run, single catch-up, retry limit, interrupted vs. manual, `every` with window/backoff), conditions, time windows, configuration (parsing, round trip, cross-references, relative paths), restic JSON (status, summary, errors, retries), exit code mapping, excludes, password file (0600/0700, never overwrite), SQLite (job lifecycle, recovery, event buffer), control socket (round trip, single instance, stale socket), `pmset` and sysfs parsers.

### Integration on the Mac (user, rclone `:local`)

| Scenario | Result |
|---|---|
| First run: generate password, create repo, back up | ✅ |
| `--exclude-caches` (directory with `CACHEDIR.TAG`) | ✅ only the tag backed up |
| Cron schedule `*/2` runs on its own | ✅ |
| `every` + `ac_only` on AC power | ✅ immediate first run |
| SIGTERM during a run | ✅ restic stopped via SIGINT, job `interrupted`, no leftover process |
| Restart after 3 h of "absence" (schedule backdated) | ✅ exactly **one** catch-up run instead of 90 |
| `run-now --wait` with progress | ✅ |
| Bandwidth rule 4000 KiB/s | ✅ measured 33 Mbit/s |
| `reload` with an invalid/valid file, disabling a plan | ✅ rejected or applied, respectively; `status` keeps working |

### Linux service on server1 (root, systemd)

| Scenario | Result |
|---|---|
| `init` → `check` → `systemctl enable --now` | ✅ |
| Back up `/etc` as root (633 files incl. `/etc/shadow`) | ✅ |
| Password file `/etc/skytender/secrets/*.password` | ✅ root, 0600, directory 0700 |
| `wake_delay = "2m"` after service start | ✅ "Wake delay, 2 min left", then started automatically |
| `systemctl stop` in the middle of a throttled run | ✅ stopped after 1 s, job `interrupted`, no restic left over |
| Logs in the journal without color codes | ✅ |

### Acceptance run: three real clouds (Mac, user, existing rclone configuration)

Configuration: pCloud and Internxt via cron `*/5`, kDrive `every = "15m"` with `ac_only`; repos under `<remote>:skytender-p1test/<node-id>`; 100 MiB of random data + 30 text files. The agent started every run **on its own, on schedule**.

| # | Plan | Start | Type | New/changed | Uploaded | Duration | Retries | Status |
|---|---|---|---|---|---|---|---|---|
| 1 | data-kdrive | 17:15:22 | initial backup (immediate, `every`) | 31 | 100 MiB | 21 s | 0 | ✅ |
| 2 | data-pcloud | 17:20:07 | initial backup (cron) | 31 | 100 MiB | 5 s | 0 | ✅ |
| 3 | data-internxt | 17:20:18 | initial backup (cron, staggered after pCloud) | 31 | 100 MiB | 13 s | 0 | ✅ |
| 4 | data-pcloud | 17:25:07 | incremental | 4 new / 1 changed | 5.0 MiB | 3 s | 0 | ✅ |
| 5 | data-internxt | 17:25:10 | incremental | 4 new / 1 changed | 5.0 MiB | 10 s | 0 | ✅ |

**Acceptance criterion met:** A node backs up autonomously on schedule to all three targets. Repos and passwords were created on the first run, plans due at the same time ran one after another, and subsequent runs transferred only the increment. The amounts are too small to draw conclusions about throughput; the phase 0 measurements apply for that.

The test repos `skytender-p1test` (~105 MiB each) were deleted with `rclone purge` on 2026-11-29 after confirmation.

## Deviations from the plan

| Plan | Implementation | Reason |
|---|---|---|
| `sqlx` | `rusqlite` (bundled) in the agent | synchronous access is sufficient, no compile-time queries needed; the server stays with `sqlx` |
| IOKit/logind notifications for sleep/wake | clock-jump detection | no FFI, same on both platforms. **Drawback:** no hook *before* sleep – restic is frozen and either continues after wake-up or fails on the connection (→ retry) |
| IOPMAssertion via FFI | `caffeinate -i -s -w <pid>` | same assertions, without FFI |
| Keychain (macOS) for secrets | password files 0600 owned by root | Keychain is awkward in a root daemon; distribution by the server and the emergency kit follow in phases 2/4 |
| `rclone.connections=8` in the invocation example | default **16** | phase 0 measurement |

## Findings

- **Resuming interrupted runs:** restic only writes its index at intervals. A run interrupted after 12 s uploaded everything again the next time (200 MiB). For initial backups lasting hours, most of the work is preserved; only the last few minutes before the interruption are lost. `prune` (phase 3) cleans up orphaned pack files.
- **Progress:** restic's `percent_done` measures reading, not uploading. With a throttled upload it quickly shows 100 % while the upload is still going. For the UI in phase 2, also show the elapsed time and uploaded bytes.
- **Memory:** restic + rclone with 16 connections peaked at 516 MB on server1. Lower `connections` for small VMs.
- **Socket path:** macOS only allows 104 bytes for Unix socket paths; with long state paths, the agent binds relatively.
- **zsh:** `"$r:path"` is read as a modifier – in scripts, use `"${r}:path"` (see phase 0).

## Open items

- Install the agent as a launchd daemon on a MacBook. Full Disk Access is settled: restic inherits it from the agent binary.
- Real sleep/wake test on a MacBook (closing the lid during a run).
- Linux laptops: `systemd-inhibit` instead of `caffeinate` (no Linux laptops planned at the moment).
- `forget/prune/check` (phase 3), server integration, mDNS, mTLS (phase 2).
