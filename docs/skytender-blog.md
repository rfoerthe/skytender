# Skytender: Ten Machines, Three Clouds, One Web UI

> **Teaser:** restic is a great backup tool – until you run it on ten machines. Then you have ten cron jobs, ten password files and no idea which laptop hasn't backed up in three weeks. Skytender puts a small, autonomous agent on every machine and sets a server with a web UI next to them. The agents find the server via mDNS, pair with an 8-character code and back up to pCloud, Internxt and kDrive on their own – even when the server happens to be down or the laptop is on a train. A look at the idea, architecture and features of a Rust project that grew in six phases from an idea into finished packages for macOS, Debian and Arch.

---

## The Starting Point

At home and in a small office, machines pile up faster than you'd think. In my case there are ten nodes:

| Node type | Count | Notes |
|---|---|---|
| MacBooks | 3 | go to sleep, leave the LAN, one of them holds ≈ 1.2 TB |
| Linux servers | 2 | one runs around the clock, one is a VM host |
| Linux VMs | 5 | bridged networking on the same subnet |

Together that's about 2 TB of data, which should go to **three independent clouds**: pCloud, Internxt and Infomaniak kDrive. All three are reachable through [rclone](https://rclone.org), and [restic](https://restic.net) can use rclone as a backend. So technically everything is there – all that's missing is the **control center**.

What I wanted:

- Central planning of **what, when and where**: directories per node, schedules, target cloud, retention.
- A **web UI** that tells me at a glance whether everything is working.
- **No IP addresses or config files** to hand out.
- Backups that **keep running without the server** – laptops travel, servers go down.
- A server that can be **moved and run in duplicate** without having to set up every agent again.

I looked at the obvious candidates. *Backrest* runs each node on its own, and its multi-host sync was experimental. *Arkeep* schedules centrally on the server – if the server goes down, nobody backs up anymore. None of the tools had discovery or a standby mode. So: build it myself, in Rust, with restic and rclone as external programs.

## The Core Idea: The Server Conducts, the Agents Play

The most important design principle of Skytender fits in one sentence: **The server is only the control plane.** Schedules, restic invocations, job history and repo passwords live on the node itself. The server tells the agents *what* to do, collects *what* they did, and raises an alarm when something is wrong. But backups always go directly from the node to the cloud.

That leads to five core principles:

1. **Agents are autonomous.** Their own scheduler, local configuration, a local SQLite database. An agent can even run without any server at all.
2. **The server pulls, the agent buffers.** The server polls status and events. If it can't be reached, the agent buffers its events and delivers them later.
3. **Trust is anchored in a fleet CA**, not in a particular server. Any server with a certificate from that CA is accepted – which is what makes moving the server and running a standby possible.
4. **Configuration is versioned and fenced.** Every configuration carries a revision and an epoch. Agents only accept something newer, from the highest epoch they know.
5. **Recovery works even without Skytender.** The repos are standard restic repos, and the passwords are additionally stored in an encrypted emergency kit.

## Architecture at a Glance

```mermaid
flowchart TB
    subgraph LAN["LAN – one subnet"]
        direction TB
        subgraph SRV["Management"]
            direction LR
            A["skytender server<br/>active · epoch N<br/>web UI · API · SQLite"]
            S["skytender server<br/>standby<br/>read-only · monitor"]
            A -- "replication every 5 min<br/>mTLS, port 8444" --> S
        end
        subgraph NODES["Nodes with agent"]
            direction LR
            M1["MacBook"]
            M2["MacBook"]
            L1["Linux server"]
            V1["VM 1 … 5"]
        end
        A -- "mDNS _cbackup._tcp<br/>HTTPS + mTLS, port 7443" --> NODES
        S -. "read-only" .-> NODES
    end
    NODES == "restic via rclone" ==> C1[("pCloud")]
    NODES == "restic via rclone" ==> C2[("Internxt")]
    NODES == "restic via rclone" ==> C3[("kDrive")]
    Admin(["Admin in the browser"]) -- "HTTPS, port 8443" --> A
```

Each node has **its own restic repo per target** under `<remote>:restic/<node-id>`, each with its own randomly generated password. Instead of `restic copy` between the clouds, there are deliberately **independent backups**: pCloud and Internxt daily, kDrive weekly. If one provider goes down or a repo gets corrupted, the other two are unaffected.

### One Binary, Five Crates

Skytender is a Cargo workspace with around 13,000 lines of Rust. Agent, server, web UI and command line all live in **a single binary** – the HTML templates and the CSS are embedded.

```mermaid
flowchart LR
    CLI["skytender<br/><i>command line</i>"]
    AG["skytender-agent<br/><i>scheduler, restic runner,<br/>maintenance, restore</i>"]
    SV["skytender-server<br/><i>DB, discovery, alarms,<br/>replication, web UI</i>"]
    PKI["skytender-pki<br/><i>fleet CA, mTLS, SPAKE2,<br/>mDNS, encryption</i>"]
    PR["skytender-proto<br/><i>config schema, API types,<br/>events</i>"]
    CLI --> AG
    CLI --> SV
    AG --> PKI
    SV --> PKI
    AG --> PR
    SV --> PR
    PKI --> PR
```

The tech stack is deliberately lean: `tokio` and `axum` for networking and HTTP, `rustls` with `ring` for TLS, `rcgen` for the private CA, `mdns-sd` for discovery, `rusqlite` for the databases, and `askama` plus htmx for the server-rendered web UI. No JavaScript build, no Node.js, no containers required.

## Discovery and Pairing: Getting There Without IP Addresses

Once a package is installed, the agent starts right away, generates its node ID and a key – and displays an **8-character pairing code**. It announces itself via mDNS as `_cbackup._tcp` with the TXT record `fleet=unpaired`. The server sees it and lists it in the web UI under "Awaiting approval".

The admin types in the code, and then the following happens:

```mermaid
sequenceDiagram
    autonumber
    participant AG as Agent
    participant SV as Server
    participant AD as Admin
    AG->>AG: Generate node ID, key pair and pairing code
    AG-->>SV: mDNS announcement with fleet=unpaired
    SV->>AD: Web UI shows "Awaiting approval"
    AD->>SV: Enter pairing code
    SV->>AG: SPAKE2 message derived from the code
    AG->>SV: SPAKE2 response
    Note over AG,SV: Both sides confirm the fingerprints<br/>of both TLS certificates via HMAC
    AG->>SV: CSR – the private key stays on the node
    SV->>SV: Fleet CA signs, sets node ID and role agent
    SV->>AG: Agent certificate and CA certificate
    AG-->>SV: mDNS announcement with fleet fingerprint
    Note over AG,SV: From now on, mTLS only, in both directions
```

Why SPAKE2 and not just "compare the code"? A password-authenticated key exchange has two nice properties: **nobody who records the exchange can guess the code offline**, and **a man in the middle gets caught**, because the certificate fingerprints of both sides go into the confirmation. On top of that, the agent generates a new code after five failed attempts.

The identity lives entirely in the certificate: the DNS SAN `<node-id>.node.cbackup` and the role as the URI SAN `urn:cbackup:role:agent|server|standby`. A dedicated `ClientCertVerifier` checks the role **during the TLS handshake itself**. So an agent certificate can never control another agent, and a foreign CA doesn't even get through the door.

One detail from the spike that turned out to matter in practice: without filtering, mDNS announces the agent on *all* interfaces – `docker0`, `veth*`, `virbr*`, `utun`, Tailscale, IPv6 link-local. That's why Skytender only announces IPv4 on real LAN interfaces, and the server keeps several addresses per node (LAN and Wi-Fi) and uses the first one that's reachable.

## Control Plane: Config Push and Status Pull

Once an agent is paired, a simple loop runs between server and agent:

```mermaid
sequenceDiagram
    participant UI as Web UI
    participant SV as Server
    participant AG as Agent
    participant CL as Cloud
    UI->>SV: Change plan, e.g. cron 0 1 * * *
    SV->>SV: validate with the agent's logic,<br/>increment revision
    SV->>AG: PUT /v1/config with rev and epoch
    AG->>AG: accept only if epoch ≥ known<br/>and rev is newer
    loop every 60 seconds
        SV->>AG: GET /v1/status and GET /v1/events
        AG-->>SV: running jobs, plan summary, events
    end
    Note over AG: Scheduled time reached – server is not consulted
    AG->>CL: restic backup via rclone
    CL-->>AG: Snapshot
    AG->>AG: job history in SQLite, buffer event
```

The web UI's forms validate with **the same logic the agent uses**. That way, a bad cron expression or an rclone remote with a path never even reaches the node.

A nice side effect when pairing: if an agent already has local plans in its `agent.toml`, the server adopts them. If you try Skytender as a standalone agent first and add a server later, you don't lose anything.

## The Agent: Schedules for Servers and for Laptops

A server and a MacBook need fundamentally different schedules. So Skytender supports two kinds:

- **Cron** in local time, for servers and VMs. Missed runs – say, because the machine was off – are caught up **exactly once** after it's switched back on, not five times in a row.
- **Opportunistic** for laptops: "at least every 24 h, between 08:00 and 23:00". The plan runs as soon as the last success is too old and all conditions are met.

For laptops, the scheduler makes this decision on every tick:

```mermaid
flowchart TD
    T(["Scheduler tick"]) --> D{"Last success older<br/>than the interval?"}
    D -- no --> W(["wait"])
    D -- yes --> F{"Inside the time window,<br/>e.g. 08:00 – 23:00?"}
    F -- no --> W
    F -- yes --> P{"On AC power?"}
    P -- no --> B1["Blocked: on battery"] --> W
    P -- yes --> K{"Battery level ≥ minimum?"}
    K -- no --> B2["Blocked: battery too low"] --> W
    K -- yes --> WD{"Post-wake delay<br/>elapsed?"}
    WD -- no --> B3["Blocked: wake delay, 3 min left"] --> W
    WD -- yes --> R{"Repo free?<br/>max. one restic per repo"}
    R -- no --> W
    R -- yes --> RUN["Start restic backup<br/>apply bandwidth rule<br/>keep Mac awake"]
    RUN --> RES{"Result"}
    RES -- success --> OK(["Record success"])
    RES -- aborted --> RE["Initial backup<br/>will resume"] --> W
    RES -- error --> RT["Retry after 30 min"] --> W
```

By the way, you can see these blocks right in the web UI ("On battery", "Wake delay, 3 min left") – no guessing why a laptop isn't backing up right now. The agent detects sleep in a platform-neutral way, from the jump between the wall clock and the monotonic clock; while a backup is running on AC power, it keeps the Mac awake with `caffeinate`.

More of the agent's capabilities:

- **Bandwidth rules** per plan and time of day, implemented with `restic --limit-upload`.
- **The agent creates repos itself**, along with a random password in a file with mode 0600. An existing repo is never overwritten.
- It cleans up **stale locks** left behind by a crash or sleep.
- **Job history** with the amount of data uploaded, throughput in Mbit/s and the number of retries by the cloud provider. Over time, that shows you which cloud is unreliable.
- **Clear exit codes:** success, warning (e.g. some files couldn't be read), error, aborted. For a large initial backup, an abort doesn't count as an error but as "will resume" – on the next run, restic skips whatever is already uploaded.

### What the Spike Revealed About the Clouds

Before the first line of production code was written, there was a spike with measurements against all three providers (4 GB of incompressible data, 500 Mbit/s upload, 16 rclone connections):

| Cloud | Upload | Download | Observations |
|---|---|---|---|
| pCloud | ~400 Mbit/s | ~657 Mbit/s | fast and stable |
| Internxt | ~140 Mbit/s | ~419 Mbit/s | benefits greatly from more connections |
| kDrive | 44–120 Mbit/s | ~560 Mbit/s | fluctuating, 400/502 errors under load |

That determined the assignment: pCloud and Internxt daily, kDrive weekly – at 6 TB it's the largest storage anyway and well suited for long retention. Extrapolated, the initial backup of the 1.2 TB MacBook takes about 7 hours to pCloud, but up to 61 hours to kDrive. That's why the initial backup is **resumable and staggered**: one target after another.

## Maintenance, Alarms and Restore

A backup that's never checked is just a hope. So Skytender schedules maintenance for each repo along with it:

| Task | Default | restic |
|---|---|---|
| Cleanup | Sundays 05:00 | `forget` per plan with its retention (7/4/12/3), then `prune` |
| Check | Wednesdays 06:00 | `check` |
| Data check | 1st of the month 07:00 | `check --read-data-subset=5%` |

Maintenance only starts after the first successful backup and respects the laptop conditions just like regular plans.

**Alarms** go out by email – and close themselves once the problem is fixed (which you're also told by email):

| Alarm | Condition |
|---|---|
| Backup failed | 2 failures in a row |
| Backup overdue | no success by half an interval after a missed cron slot, or for 3 × "at least every …"; not while the node is offline |
| Check failed | immediately, with restic's repair hint |
| Node unreachable | for more than 168 h |
| Active server down | reported by the standby after 15 min |
| Token can't be renewed | with instructions for re-authenticating |
| Certificate expiring, restic too old, rclone remote missing | … |

And what if the server is gone at the very moment backups start failing? Then **the agent sends the email itself**. The SMTP configuration is distributed to it as a secret for exactly that purpose.

**Restore** works through a snapshot browser in the web UI: pick a snapshot, click through the directories, select files or folders. By default everything lands in a new folder under `/var/tmp/skytender-restore` – which is guaranteed not to overwrite anything. If you want, you can restore to a directory of your choice or to the original location, with four modes for existing files: never, if newer, if changed, always.

## The OAuth Problem: One Token for All Nodes

One feature that only became necessary in production nicely illustrates why central control pays off. You can upload the `rclone.conf` in the web UI; the server stores it encrypted and distributes it to all nodes. For pCloud that's no problem – its token doesn't expire.

kDrive, however, uses OAuth with **rotating refresh tokens**. When node A renews the token, the refresh token on node B becomes worthless – `invalid_grant`, and B stops backing up. The fix in version 0.3.0: **only the server renews.**

```mermaid
sequenceDiagram
    participant AD as Admin
    participant SV as Server
    participant OA as kDrive OAuth
    participant N1 as Node A
    participant N2 as Node B
    AD->>SV: Upload rclone.conf
    SV->>SV: Refresh token into the vault,<br/>create a copy without the refresh token
    SV->>N1: rclone.conf without refresh token
    SV->>N2: rclone.conf without refresh token
    loop 45 minutes before expiry
        SV->>OA: Renew token with rclone
        OA-->>SV: new access and refresh token
        SV->>N1: PUT /v1/rclone/tokens – access token only
        SV->>N2: PUT /v1/rclone/tokens – access token only
    end
    Note over N1,N2: A running rclone picks up the new token,<br/>even in the middle of a long upload
    alt Renewal fails
        SV->>AD: Alarm email with instructions for rclone authorize
    end
```

The nodes never see the refresh token. They all share one access token without locking each other out. And if the token expires on a laptop that hasn't seen a server in days, the job fails with a clear message instead of rclone's confusing advice to run `rclone config reconnect`.

## Moving and Standby: No Split-Brain

The server may only be the control plane, but in the long run you still don't want to lose it. Skytender offers three tools for that:

- **Fleet bundle:** CA, vault key and database in a single file encrypted with argon2id and ChaCha20-Poly1305. With it, you move the server to another machine or set up a standby.
- **Standby:** A second server replicates the database every 5 minutes (`VACUUM INTO` over a dedicated mTLS interface), polls the agents read-only, and reports when the active server goes down.
- **Rebuild from the CA alone:** Even without a database, a server reconstructs all targets, sources and plans from the agents – after all, they carry their configuration with them anyway.

The heart of it all is the **epoch**. Every promotion increments it, and every agent remembers the highest one it has seen:

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Active: server init<br/>epoch 1
    [*] --> Standby: import-bundle --standby
    Standby --> Active: promote<br/>epoch + 1
    Active --> Demoted: sees a higher epoch<br/>at the agents
    Demoted --> Standby: set up again<br/>as standby
    Demoted --> Active: promote<br/>epoch + 1
```

What happens when the old server comes back after an outage, while the standby has long since taken over?

```mermaid
sequenceDiagram
    participant OLD as Old server, epoch 3
    participant NEW as Standby
    participant AG as Agent
    Note over OLD: goes down
    NEW->>NEW: Alarm after 15 min,<br/>admin runs promote
    NEW->>AG: Configuration with epoch 4
    AG->>AG: remembers epoch 4
    Note over OLD: comes back
    OLD->>AG: Configuration with epoch 3
    AG-->>OLD: rejected – stale epoch
    OLD->>OLD: demotes itself
```

Promotion is deliberately **manual**. Automatic failover in a home network with two servers invites exactly the split-brain the epoch is meant to prevent. The key point: not a single agent has to be re-paired, because it trusts the fleet CA, not a particular server.

## Security and the Emergency Kit

A backup system sits on top of all your data. The security measures at a glance:

- **mTLS only** between agent and server, with certificates from the private fleet CA; role check during the handshake.
- **SPAKE2 pairing**, bound to both certificates; the agent's key never leaves the node.
- **Least privilege:** The server runs as the unprivileged user `skytender` in a systemd sandbox. Only the agent runs as root, so restic can read everything.
- **Encrypted secrets:** repo passwords on the node with mode 0600, on the server in the vault with ChaCha20-Poly1305.
- **Web UI** over HTTPS only, admin password with argon2, session cookie `HttpOnly`, `Secure`, `SameSite=Strict`.
- **Certificates** are renewed by the server itself – agent and server certificates 60 days before expiry, without a restart.

In the end, though, there's an uncomfortable truth: **without the repo password, a restic backup is garbage.** That's why the server collects all repo passwords and rclone configurations in encrypted form and exports them as an **emergency kit**. `skytender kit open` opens the kit even without a running server – including instructions on how to get at the data with plain restic and rclone:

```mermaid
flowchart LR
    KIT["Emergency kit<br/>encrypted"] -- "skytender kit open" --> PW["Repo passwords<br/>per node and target"]
    KIT -- "skytender kit open" --> RC["rclone.conf<br/>with current tokens"]
    PW --> R["restic -r rclone:pcloud:restic/node-id<br/>restore latest"]
    RC --> R
    R --> D[("Data is back")]
```

The fleet bundle and emergency kit belong offline, in a password manager or on paper. The web UI reminds you of that.

## Installation in Three Steps

Packages are available for **Debian/Ubuntu** (amd64, arm64), **Arch/EndeavourOS** (x86_64, aarch64) and **macOS** (universal binary, signed and notarized). All of them can be built on a Mac – the Linux packages via Lima VMs or `cargo-zigbuild`.

```bash
# 1. Install the agent on every node – it then shows the pairing code
sudo apt install ./skytender_2.0.0-1_amd64.deb

# 2. Set up the server: creates the fleet and starts the service
sudo skytender server setup --name home

# 3. Open https://<server>:8443 and pair the agents under "Awaiting approval"
```

Every node needs restic 0.17 or later and rclone. Debian 12 and Ubuntu 24.04 ship restic versions that are too old – the rollout guide lists where to get newer ones.

## How the Project Came About

Skytender was built in six phases, each with its own acceptance and its own test log:

```mermaid
flowchart LR
    P0["Phase 0<br/><b>Spike</b><br/>mDNS, mTLS,<br/>cloud throughput,<br/>Full Disk Access"]
    P1["Phase 1<br/><b>Agent</b><br/>scheduler,<br/>laptop logic,<br/>restic runner"]
    P2["Phase 2<br/><b>Server</b><br/>web UI, pairing,<br/>config push, alarms"]
    P3["Phase 3<br/><b>Maintenance</b><br/>forget, prune, check,<br/>restore"]
    P4["Phase 4<br/><b>HA</b><br/>bundle, standby,<br/>epoch, emergency kit"]
    P5["Phase 5<br/><b>Packages</b><br/>.deb, Arch, .pkg,<br/>certificates"]
    P0 --> P1 --> P2 --> P3 --> P4 --> P5
```

The spike at the start paid for itself several times over. It confirmed that macOS **passes Full Disk Access on** from the launchd daemon to the restic it launches – otherwise the whole architecture, with an agent as the parent process on the Mac, wouldn't have worked out. It uncovered the flood of mDNS interfaces on Docker hosts. And it showed early on that kDrive and Internxt would need special handling for their tokens – which is exactly what ended up requiring central token renewal in version 0.3.0.

## Conclusion

Skytender doesn't reinvent backup – restic and rclone do the actual work, and that's how it should be. What Skytender adds is the **layer on top**: discovery without configuration, central planning without a central single point of failure, alarms that close themselves, and a restore path that works even without Skytender if it has to.

Looking back, the most important design decision was the strict separation of control plane and data plane. Because the agents are autonomous, the server was allowed to be simple: one SQLite database, a server-rendered web UI, manual promotion. And because trust is anchored in the fleet CA rather than in a server, moving the server and running a standby became almost a by-product.

The code is available on GitHub under the MIT license: [github.com/rfoerthe/skytender](https://github.com/rfoerthe/skytender).
