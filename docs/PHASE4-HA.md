# Phase 4 – Moving, Standby, Emergency Kit

As of: 2026-11-29 · Acceptance criterion: **server move and failover rehearsed without re-pairing** → met across two machines (Mac ↔ server1), see [Tests](#end-to-end-test)

## What was built

### Server roles (`<data>/role.json`, not replicated)

| Role | Certificate | Behavior |
|---|---|---|
| **active** | `server` | pairs, pushes configuration, collects secrets, reports alarms |
| **standby** | `standby` | fetches a DB snapshot from the active server every 5 min, polls agents read-only, web UI read-only; raises an alarm when the active server has been missing for > 15 min and then takes over the backup alarms |
| **demoted** | `server` | detects that agents know a higher epoch → stops changing anything, banner + alarm |

A banner on every page shows the role. In standby and demoted mode, changes are blocked on the server side. The only things still allowed are promotion, test email, bundle/kit download and "Poll status now".

### Server API for replication (port 8444)

A dedicated listener with a **mandatory** fleet certificate, roles `server`/`standby`. `GET /v1/replica/info` and `GET /v1/replica/snapshot` (SQLite via `VACUUM INTO`). The standby loads the snapshot using the SQLite backup API. It keeps its own alarms in memory; otherwise the replica would overwrite them on every sync.

### Promotion and fencing

- **Promotion** (UI "Settings → Promotion" or `skytender server promote`):
  - new server certificate with role `server`
  - **epoch + 1**, role active
  - email "Server … is now active"

  The agents adopt the new epoch's configuration on the next poll.
- **Fencing:** agents reject configuration from a lower epoch (409, since phase 2). What's new is that the rejected server then **demotes itself** and raises an alarm.
- **Epoch header:** every request from a server carries `x-cbackup-epoch`. The agent only counts contacts from servers with the current epoch as "server present". See the bug found below.

### Fleet bundle

`CBSEAL01` container (argon2id 64 MiB/3 → ChaCha20-Poly1305) with the CA certificate and key, the vault key, the epoch and optionally the database. Export via the UI (Settings) or `skytender server export-bundle --out … [--no-db]`.

| Import | Command | Result |
|---|---|---|
| **Move** | `skytender server import-bundle <file>` | new server ID, same CA, **epoch + 1**; an old server that's still running is rejected and demotes itself |
| **Standby** | `… --standby <active-server>:8444` | certificate `standby`, epoch unchanged, replication |
| **CA only** | `… --ca-only` | empty DB, new admin password; the server **adopts targets, sources and plans from the agents**, including their revision |

### Emergency kit

- Agents serve `GET /v1/secrets` (role `server` only): repo passwords and the contents of the rclone configuration.
- The status includes a fingerprint of the secrets. The active server only fetches them when they change and stores them **encrypted** in its DB (vault key `fleet/vault.key`, included in the bundle).
- Create a kit: UI "Settings → Emergency kit" or `skytender server emergency-kit --out …`, encrypted with a passphrase.
- Open a kit without a server: `skytender kit open <file> [--out DIR]`. This outputs the repositories, passwords, rclone configuration and instructions for plain restic.
- The Settings page shows from which nodes the secrets were collected and when, and which nodes are missing.

### Email directly from the agent

- The server distributes its SMTP settings along with the configuration.
- An agent sends email itself if **no current server has polled it within "Agent emails on its own after … minutes"** (default 24 h) **and** a plan fails at least 2× in a row.
- It sends one email per failure streak and re-arms after a success.

## End-to-end test

Setup: agents on **server1** (systemd, root) and on the **Mac** (port 7444). Servers on both machines in turn. SMTP receiver on the LAN so that agents can send email too.

| # | Scenario | Result |
|---|---|---|
| 1 | Server A (Mac) pairs both agents, adopts server1's local plans, distributes SMTP | ✅ |
| 2 | Secrets collected (server1 2 repos, Mac 1); updated immediately after the first Mac backup | ✅ |
| 3 | Emergency kit via the UI: mismatched passphrase confirmation rejected, file contains no plaintext, `kit open` with a wrong passphrase rejected | ✅ |
| 4 | **Disaster drill:** password from the kit, plain `restic` (without Skytender) lists the 11 snapshots on server1 | ✅ |
| 5 | Bundle from A via the UI → imported on server1 as **standby B** | ✅ same CA, own server ID, role standby |
| 6 | B replicates; a change on A shows up on B after ~6 s; B's UI read-only with banner | ✅ |
| 7 | **A switched off** → after 54 s, B reports "Active server … unreachable" by email | ✅ |
| 8 | **Promotion of B** via the UI → epoch 2; both agents adopt it; a new plan on B lands on server1 | ✅ |
| 9 | **A comes back** → push with epoch 1 rejected → A demotes itself (banner, lock, alarm email); server1 keeps epoch 2 | ✅ |
| 10 | **Move:** bundle from B (CLI) → server C on the Mac, epoch 3; B (still running) demotes itself | ✅ no plans lost |
| 11 | **CA only:** bundle without DB → server D with an empty DB adopts all 6 plans, 3 targets (with maintenance schedules) and secrets from the agents, epoch 4 | ✅ |
| 12 | **Email from the agent:** D stopped, only the demoted B still polls, plan fails → email comes from the agent itself | ✅ (after a bug fix, see below) |

Not a single re-pairing in the whole chain A → B → C → D. Unit tests: **59** (agent 33, server 9, PKI 10, proto 7), plus tests for the container/vault, bundle export/import in all three variants, DB snapshot/restore and the kit output.

## Bugs found and fixed during testing

- **Email fallback silent while an old server keeps polling.** The demoted server B kept polling the agent read-only. The agent counted that as "server present" and didn't send email. But B didn't even know about the new plan, because its DB was stale, so nobody raised an alarm. Now every server sends its epoch along, and the agent only counts contacts with the current epoch.
- The fallback email said "for 0 h"; short durations are now given in minutes.

## Security

- **Bundle and kit** are encrypted with argon2id (64 MiB, 3 passes) and ChaCha20-Poly1305; the passphrase must be at least 12 characters. Anyone with the bundle and its passphrase can take over the fleet (CA key). Anyone with the kit and its passphrase can read all backups. Both belong offline, in a password manager or on paper.
- **`/v1/secrets`** only serves role `server`, not a standby. The standby receives the encrypted secrets via replication, and it has the key from the bundle.
- The emergency kit contains the nodes' rclone configuration **including cloud tokens**. Opening it (`kit open --out`) creates plaintext files (0600). Delete them after use.

## Deviations from the plan

| Plan | Implementation | Reason |
|---|---|---|
| `age` for encryption | own container with argon2id + ChaCha20-Poly1305 (ring) | no additional dependency; both building blocks were already in the project |
| Repo passwords generated by the server | still generated on the node; the server collects them encrypted | no migration of existing repos needed |
| Standby replication "every 5 min" | 5 min by default, configurable per standby in `role.json` (test: 20 s) | – |

Test setup torn down (2026-11-29):
- Standby B on server1 stopped, `~/skytender-standby` deleted.
- server1 brought up to date and unpaired; it runs with its local `agent.toml` again.
- On the Mac, test agent and SMTP receiver stopped.
- Test fleets A–D, bundles, emergency kit and admin passwords deleted from the scratchpad.

## Open items

- Restore on a **different** node, e.g. data from a stolen laptop onto a replacement machine. The passwords are now on the server; the UI feature is still missing.
- Automatic promotion is deliberately not planned: a human decides, and fencing prevents split-brain.
- Phase 5: packages, system user, certificate renewal (agent certificates 825 days, web 397 days).
