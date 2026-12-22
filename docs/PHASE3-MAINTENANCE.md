# Phase 3 – Maintenance & Restore

As of: 2026-11-29 · Acceptance criterion: **restore of a file or directory via the UI** → met on server1 (Linux, root), see [Tests](#end-to-end-test)

## What was built

### Tasks instead of just plans

The agent's scheduler now schedules **tasks**: every backup plan, plus three maintenance tasks for each target in use. The same rules apply as for backups: cron, single catch-up, retry after errors, laptop conditions, one run per repo.

| Task | Key | Default (cron, local time) | restic |
|---|---|---|---|
| Cleanup | `prune:<target>` | Sun 05:00 | `forget --host <node> --tag plan:<plan> --group-by '' --keep-daily/weekly/monthly/yearly` **per plan** with its retention, then a single `prune` |
| Check | `check:<target>` | Wed 06:00 | `check` (structure) |
| Data check | `verify:<target>` | 1st of the month 07:00 | `check --read-data-subset=5%` (downloads a sample) |

- The schedules are attached to the **target** and apply to every node repo on that target. You set them in the target form; leaving one empty disables that task.
- Maintenance only starts **after the first successful backup** to that target. Until then, it shows "waiting for first backup".
- Maintenance adopts the **strictest laptop conditions** of the plans using the target: AC power if any plan requires it, the highest battery level and the longest wake delay.
- `forget` only works on snapshots of its own host and plan. Snapshots of deleted plans (unless deleted along with the plan, see below) and foreign snapshots are left untouched. A plan with retention 0/0/0/0 is never thinned out.
- A target whose last plan on a node was deleted (keeping the backups) or moved stays in the node's configuration, so its snapshots can still be browsed and restored and its repo password stays in the emergency kit. It gets no maintenance. Deleting the target under Targets ends this.
- Restores run immediately, even beyond `max_parallel_jobs` and in parallel with a backup. They only wait while maintenance is running in the same repo (`prune` takes an exclusive lock).

### Snapshot browser and restore (web UI)

- **Node page → "Maintenance & Snapshots":** status per target and task, "Run now", links to the snapshots per target.
- **Snapshot list** (live from the agent, `restic snapshots --no-lock`): time, ID, plan, paths, files, size.
- **Browser** (`restic ls --no-lock`, one level): directories first, path bar, selection via checkbox, including "entire directory".
- **Restore job:**
  - **Destination:** new folder `<restore_dir>/<date>-<snapshot>` (default `/var/tmp/skytender-restore`, mode 0700, overwrites nothing) or a directory of your choice. With `/` it goes back to the original location. A chosen destination that doesn't exist yet is created like the nearest existing folder above it: same owner and group, same permissions without write access for others (so `/home/me/restore` belongs to `me`).
  - **Existing files:** `never` (default), `if-newer`, `if-changed` or `always`.
  - The restore runs as a job with progress and shows up in the history with its result, e.g. "21 file(s), 2.7 MiB → /var/tmp/skytender-restore/…".

### Deleting a plan with its backups

"Delete" in the plans table asks whether to keep the plan's backups. Deleting them needs the admin password.

- **Dialog:** the snapshots come from the live list, the space to be freed from `restic forget --prune --dry-run --no-lock` for exactly these snapshots. That can take minutes on slow storage, so it is loaded separately and you don't have to wait for it.
- **Order:** the agent accepts the request and stores it in its database, then the server deletes the plan. If the agent is offline or refuses, nothing is deleted.
- **Job `delete:<plan>`:** `forget <snapshot IDs>`, then `prune`. It runs alone on the repo, also without restores. A running backup of the plan is cancelled first.
- **What goes:** snapshots whose plan tag is this plan's, taken up to the time of the request. A new plan of the same name keeps its own. Other plans' snapshots, and data they share, stay. The repo and its password stay too.
- **Interruptions:** after an agent restart the job starts again; after a failure it is retried with `retry_delay`, up to `max_retries` times. "Stop" ends it for good.

### Agent API (new)

| Method | Path | Access |
|---|---|---|
| GET | `/v1/targets/{target}/snapshots` | server/standby |
| GET | `/v1/targets/{target}/snapshots/{id}/ls?path=` | server/standby |
| GET | `/v1/targets/{target}/plans/{plan}/reclaimable` | server/standby |
| POST | `/v1/targets/{target}/plans/{plan}/delete-backups` | server only |
| POST | `/v1/restore` | server only |
| POST | `/v1/maintenance/{target}/{prune\|check\|verify}/run` | server only |

The agent validates restore jobs itself: the snapshot ID must be hexadecimal, paths must be absolute and must not contain `..`, the destination must be absolute, and the overwrite mode must be a known one. The role is checked before the body is read.

### CLI (new)

```bash
sudo skytender agent snapshots local-a                       # snapshot list
sudo skytender agent ls local-a 9a028603 /etc                # one directory level
sudo skytender agent restore local-a 9a028603 /etc/hostname  # → /var/tmp/skytender-restore/<date>-<ID>
sudo skytender agent restore local-a 9a028603 /etc/hosts --to / --overwrite if-changed
sudo skytender agent run-now prune:local-a                   # run maintenance manually
```

### Alarms (new)

| Alarm | Condition |
|---|---|
| `check` | check or data check failed → **immediately**, with the restic message including the repair command |
| `failed` | cleanup failed 2× in a row |

## End-to-end test

Setup: test server on the Mac, agent on **server1** (systemd, root). server1 brought 31 jobs from phases 1/2 along in its database; the **schema migration** (new columns `kind`, `detail`) ran without errors on startup. When pairing, the server adopted the local plans.

| Scenario | Result |
|---|---|
| Maintenance tasks per target with default schedules in the status and in the UI | ✅ |
| Snapshot list local-a (21 snapshots of `/etc`) | ✅ |
| Browse `/etc` in the browser | ✅ directories first, sizes, modification times |
| **Restore `/etc/hostname` + directory `/etc/pacman.d` via the UI** into the restore folder | ✅ 21 files; content identical, owner/permissions/mtime preserved (restic doesn't back up sockets) |
| Restore to the original location, `never`, after `a.txt` was modified and `b.txt` deleted | ✅ `b.txt` back, `a.txt` untouched |
| Same with `if-changed` | ✅ `a.txt` back to the original |
| "Run now": cleanup local-a | ✅ 19 of 21 snapshots removed (see findings) |
| "Run now": check, data check 5 % | ✅ no errors |
| Data file deleted in the test repo → check | ✅ failed, **immediate alarm** with the pack ID and `restic repair packs …` |

Unit tests: **54** (agent 33, PKI 8, proto 7, server 6), green on macOS and Linux. New ones include tests for task generation with merged conditions, the `ls` parser, `forget` counting, error texts from restic JSON, and protecting sources from default excludes.

## Bugs found and fixed during testing

- **Default exclude swallows a selected source.** The Linux default excludes contain `/var/tmp`. A source `/var/tmp/…` was therefore excluded entirely, and the backup still reported "ok" with 0 files. Now a default exclude without wildcards is dropped if it contains an explicitly selected source. The exclude file notes this in a comment.
- **Uninformative check errors.** With `--json`, restic reports errors as JSON on stdout, not on stderr. These messages are now collected: the first error message, restic's repair command and the fatal text.

## Findings

- **restic additionally keeps the oldest snapshot** as long as there are fewer periods than the rule allows (behavior since 0.17). With one day of history and "7 daily", 2 snapshots were therefore left: the newest and the first.
- **`prune` frees nothing when data is unchanged.** The removed `/etc` snapshots all shared data and trees, hence "0 B freed". Space only gets freed when data changes.
- **Restore runs as root and preserves owners and permissions.** That's why the default restore folder has mode 0700, so that restored confidential files (e.g. from `/etc`) aren't left lying around world-readable.
- **Test scripts:** `ssh` without `-n` swallows the remaining lines of a heredoc script.

Test setup torn down (2026-11-29): server1 unpaired; it runs with its local `agent.toml` again (3 plans plus maintenance). The test fleet, restore folder, test source, the damaged test repo `repos/c` and `local-c.password` are deleted.

## Open items

- Restore to a **different** node, e.g. data from a broken laptop onto a replacement machine. For that, the destination node needs to know the other repo's password; this comes with the emergency kit in phase 4.
- Downloading individual files directly in the browser (via `restic dump`) would be a small addition.
- `repair index/packs/snapshots` via the UI: deliberately not automated; the commands are included in the alarm.
