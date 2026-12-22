# Phase 2 – Server MVP

As of: 2026-11-29 · Acceptance criterion: **all nodes centrally scheduled and monitored** → met in the test setup (server on the Mac, agents on server1 [systemd, root] and on the Mac), see [Tests](#end-to-end-test)

## What was built

```
crates/skytender-pki/      Fleet CA, identity, rustls configurations, SPAKE2 pairing, HTTP over TLS, mDNS
crates/skytender-proto/    + api.rs: agent API types, ManagedConfig, NodeStatus
crates/skytender-agent/    + api.rs (HTTPS/mTLS API), identity.rs (key/certificate/code), config overlay with fencing
crates/skytender-server/   fleet · db · agents · alerts · mail · auth · web (+ templates/, static/)
packaging/               + server services for systemd and launchd
```

### Discovery and pairing

- Agents announce themselves via mDNS as `_cbackup._tcp` (TXT `id`, `name`, `v`, `os`, `fleet`), only over IPv4 on physical LAN interfaces (filter from phase 0).
- The server sorts discovered agents into: **awaiting approval** (`fleet=unpaired`), **paired** (fingerprint of its own CA) or **other fleet**.
- **Pairing via SPAKE2.** The agent displays a code such as `TFD3-3Q3X` (log or `skytender agent pairing-code`), which the admin enters in the UI. Both sides use it for a SPAKE2 exchange and confirm the fingerprints of **both** TLS certificates via HMAC.
  - A wrong code or a man in the middle is detected before any certificate is issued.
  - Nobody can brute-force the code offline. After 5 failed attempts the agent generates a new code.
- The agent's key never leaves the node. The server only signs the CSR, setting the identity and role itself.
- **Adoption on pairing.** If an agent has local plans (phase 1 mode) and the server has none for it yet, the server adopts its targets, sources and plans and pushes them back unchanged. Tested with server1: 3 plans.
- **Recognition.** After a server restart, or for a second server with the same CA, agents are recognized by the fleet fingerprint and managed without re-pairing.

### Agent API (port 7443, HTTPS, mTLS)

| Endpoint | Access | Result in testing |
|---|---|---|
| `GET /v1/info` | everyone | 200 |
| `POST /v1/pair/start`, `/finish` | unpaired only, with client certificate | paired: rejected |
| `GET /v1/status`, `/v1/events?since=` | role server/standby | without certificate 401 |
| `PUT /v1/config`, `POST /v1/plans/{name}/run` | role server only | without certificate 401 (role is checked before the body) |

The **role check happens during the TLS handshake** (dedicated `ClientCertVerifier`): a valid fleet certificate with role `agent` already fails when the connection is established. That was the recommendation from phase 0, and it's covered by a unit test.

### Configuration, rev and epoch

- The server manages targets (global), sources, plans and the number of parallel jobs per node. Every change increments the node's revision; changes to a target only affect the nodes that use it.
- The agent layers the server configuration as `managed.json` on top of the local `agent.toml`. Identity, paths, `listen`, `mdns`, `rclone_transport` and `read_concurrency` remain local.
- **Fencing.** The agent remembers the highest epoch it has seen (`<state_dir>/epoch`).
  - It only accepts a higher epoch, or the same epoch with a higher revision.
  - It answers everything else with 409. The server then reports "another server is active".
  - With the same epoch and a higher agent revision (e.g. a restored server DB), the server bumps its revision and pushes again.
- The server validates plans and sources **with the agent's validation logic**. Anything invalid, such as a broken cron expression, never even reaches the node.

### Polling and alarms

- Every 30 s, and immediately after every change or new agent, the server fetches status and new events. The job history is built from the events.
- Alarms open and close themselves and are reported by email (SMTP):

| Alarm | Condition |
|---|---|
| `failed` | ≥ 2 failures in a row (with the last error message) |
| `overdue` | no success by half an interval after a missed cron slot (daily → 36 h after the last run, weekly → 10.5 d, Mon–Fri → Monday 12 h after the slot) or for 3 × `every` (daily laptop → 72 h; longer if the time window is closed). Counted from when the plan was created, enabled or got its schedule or target, if that is later. Not raised while the node is offline: `unreachable` covers that. If it was offline when the backup was due, it first gets 3 h online (added up over several sessions) to catch up |
| `unreachable` | node not reached for more than 168 h (configurable in the UI) |
| `remote` | rclone remote of a target in use is missing on the node |
| `config` | configuration rejected or epoch conflict |

### Web UI (axum + askama + htmx, embedded in the binary)

- **Overview:** alarms; nodes with reachability, plan summary, configuration state and running jobs; nodes awaiting approval (with a code field); foreign fleets. Refreshes every 10 s.
- **Node:** plans with status, next scheduled run and blocks, "Back up now", running jobs with progress, recent runs (upload, Mbit/s, retries, snapshot), events, sources, node settings (parallel jobs, static address for nodes without mDNS). Refreshes every 5 s.
- **Forms** for sources, plans (cron or "at least every", time-of-day window, laptop conditions, bandwidth, retention) and targets. Settings a form has no field for (further bandwidth rules, download limits, `password_file`) are shown and kept. **Settings:** SMTP, test email, alarm threshold, fleet info, CA certificate download, alarm history.
- **Login** with an admin password (argon2). Session cookie `HttpOnly; Secure; SameSite=Strict`, sessions in memory only (log in again after a server restart).

## End-to-end test

Setup: server on the Mac (test fleet in the scratchpad, web UI on `127.0.0.1:8443`), agent on **server1** as a systemd service (root, port 7443, existing phase 1 plans), second agent on the **Mac** (user, port 7444, local repos). The UI was driven via `curl` with a verified certificate (`--cacert`) and checked visually in the browser.

| Scenario | Result |
|---|---|
| Discovery of both agents | ✅ < 1 s after server start, both with LAN and Wi-Fi addresses |
| Login without/with wrong/with correct password | ✅ redirect / rejected / session |
| Pairing with a wrong code | ✅ "Wrong pairing code", no certificate issued |
| Pairing server1 with the correct code | ✅ paired, **3 local plans adopted**, pushed as rev 1, agent now managed |
| Mac agent entirely via the UI: pair, target, source, plan, "Back up now" | ✅ run successful, job and events in the UI |
| Invalid cron expression in the form | ✅ rejected with a message, nothing pushed |
| Test email via SMTP | ✅ (local SMTP receiver) |
| Alarm "2 failures in a row" (source doesn't exist) | ✅ alarm + email with the restic error message |
| Alarm "rclone remote missing" | ✅ alarm + email |
| Plans deleted → alarms disappear | ✅ both closed, OK emails |
| Epoch 1 → 2 (standby promoted) | ✅ both agents adopt epoch 2 |
| Server with old epoch 1 comes back | ✅ agent rejects (409), keeps the epoch 2 configuration, server reports "another server active" by email |
| Server restart | ✅ agents immediately recognized as paired via the fleet fingerprint, alarm cleared |
| Agent restart (server1) | ✅ stays paired and managed |
| API access without a client certificate | ✅ `info` 200, `status`/`events`/`config` 401 |

Unit tests: **49** (agent 28, PKI 8, proto 7, server 6), green on macOS and Linux. On top of that, TLS handshake tests: server and standby are accepted, role `agent` and a foreign CA are rejected, an unpaired agent sees no identity.

## Deviations from the plan

| Plan | Implementation | Reason |
|---|---|---|
| `sqlx` in the server | `rusqlite` as in the agent | a single SQLite library; synchronous access is sufficient for ~10 nodes |
| Pairing: HMAC with the code over the fingerprints | **SPAKE2** + HMAC confirmation | With plain HMAC, a fake agent or server could guess the 40-bit code offline. SPAKE2 only allows online attempts. |
| Distribute rclone remotes centrally | initially local per node; **after 0.1.0** optionally central: upload rclone.conf under "Targets", and the server distributes it with the configuration | The server shows a node's remotes and raises an alarm for missing ones. |
| Repo passwords generated by the server | still generated on the node | collected by the server with the emergency kit in phase 4 |
| Role as URI SAN in the web certificate too | web certificate without a role URI, only hostnames/IPs, 397 days | macOS `curl` (LibreSSL) rejects `urn:` URIs without a host. For mTLS between agent and server (rustls only), the role stays in the SAN. |

## Findings

- **zsh word splitting:** `$VAR` containing several arguments isn't split in zsh. So test scripts are written in bash (the same trap as `$r:path` in phase 0).
- **root on server1 already has rclone remotes** (pcloud, kdrive, internxt). So the "remote missing" alarm rightly didn't fire. Nothing was backed up to the cloud targets; the test plan for them only ran once a year.
- **Sessions in memory only:** After a server restart you have to log in again. That's intentional; if you want it otherwise, they could be replicated with the standby in phase 4.

## Open items / next phases

- Phase 3: `forget --prune`, `check`, snapshot browser, restore via the UI. The retention values are already in the plans.
- Phase 4: fleet bundle export/import, standby with replication and promotion (epoch fencing is in place and tested), emergency kit with collection of repo passwords, email directly from the agent when no server is reachable.
- Phase 5: dedicated system user for the server, certificate renewal, packages.
- Test setup torn down (2026-11-29): server1 was unpaired (`skytender agent unpair`) and runs with its local `agent.toml` again. Test server, Mac test agent and test fleet including the CA were deleted.
