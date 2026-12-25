//! Talking to agents: connecting, Pairing, fetching status/events, pushing config.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use http::{Method, StatusCode};
use skytender_pki::identity::{Role, fingerprint, identity_of, node_dns};
use skytender_pki::net::{Conn, HttpError};
use skytender_pki::pairing::{self, LABEL_AGENT, LABEL_SERVER};
use skytender_proto::api::{
    ConfigConflict, LsEntry, ManagedConfig, ManagedSettings, Message, NodeStatus, PairFinishRequest, PairStartRequest,
    PairStartResponse, RcloneTokens, Reclaimable, RestoreRequest, SnapshotInfo,
};
use skytender_proto::event::Event;

use crate::State;
use crate::db::{NodeRow, NodeState};
use crate::role::Mode;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Epoch of the requesting server; the agent only counts contacts from current servers.
pub const EPOCH_HEADER: &str = "x-cbackup-epoch";
const EVENT_PAGE: usize = 1000;

/// Candidate addresses: static address first, then those found via mDNS.
async fn candidates(node: &NodeRow) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    if let Some(s) = node.static_addr.as_deref().filter(|s| !s.trim().is_empty()) {
        let s = s.trim();
        let with_port = if s.contains(':') { s.to_string() } else { format!("{s}:{}", node.port) };
        if let Ok(addrs) = tokio::net::lookup_host(with_port).await {
            out.extend(addrs.filter(|a| a.is_ipv4()));
        }
    }
    for a in &node.addrs {
        if let Ok(ip) = a.parse() {
            out.push(SocketAddr::new(ip, node.port));
        }
    }
    out.dedup();
    out
}

/// Connects to the agent (mTLS; with the pairing client when pairing).
pub async fn connect(st: &State, node: &NodeRow, for_pairing: bool) -> Result<Conn> {
    let fleet = st.fleet();
    let cfg = if for_pairing { fleet.pairing.clone() } else { fleet.client.clone() };
    let addrs = candidates(node).await;
    if addrs.is_empty() {
        bail!("no known address (mDNS or static address)");
    }
    let mut last = None;
    for a in addrs {
        match Conn::connect(a, &node_dns(&node.id), cfg.clone(), CONNECT_TIMEOUT).await {
            Ok(mut c) => {
                c.set_header(EPOCH_HEADER, &st.db.epoch()?.to_string())?;
                if !for_pairing {
                    let id = identity_of(&c.peer_cert)?;
                    if id.id != node.id || id.role != Role::Agent {
                        bail!("peer is {} ({}), expected {}", id.id, id.role, node.id);
                    }
                }
                return Ok(c);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| anyhow!("unreachable")))
}

/// Pairs with an unpaired agent using the code.
pub async fn pair(st: &State, node: &NodeRow, code: &str) -> Result<String> {
    if node.state == NodeState::Paired {
        bail!("Node is already paired");
    }
    if st.mode() != Mode::Active {
        bail!("only the active server can pair");
    }
    let mut conn = connect(st, node, true).await?;
    let agent_fp = fingerprint(&conn.peer_cert);
    let server_fp = st.fleet().server_cert_fingerprint()?;
    let (ex, msg) = pairing::start(code)?;
    let resp: PairStartResponse =
        conn.json(Method::POST, "/v1/pair/start", Some(&PairStartRequest { spake: hex::encode(msg) })).await?;
    if resp.node_id != node.id {
        bail!("agent reports Node ID {}, expected {}", resp.node_id, node.id);
    }
    let key = ex.finish(&hex::decode(&resp.spake).context("spake is not hex")?)?;
    let tag = hex::decode(&resp.confirm).context("confirm is not hex")?;
    if !key.verify(LABEL_AGENT, &agent_fp, &server_fp, &tag) {
        bail!("wrong pairing code (or a different device is answering)");
    }
    let cert_pem = st.fleet().ca.sign_csr(&resp.csr_pem, &node.id, Role::Agent)?;
    let fin = PairFinishRequest {
        confirm: hex::encode(key.confirm(LABEL_SERVER, &agent_fp, &server_fp)),
        ca_pem: st.fleet().ca.cert_pem.clone(),
        cert_pem,
    };
    let done: Message = conn.json(Method::POST, "/v1/pair/finish", Some(&fin)).await?;
    st.db.set_paired(&node.id, &resp.node_name, &resp.os, &st.fleet().fingerprint())?;
    tracing::info!(node = %node.id, name = %resp.node_name, "Node paired: {}", done.message);
    st.poke.notify_one();
    Ok(resp.node_name)
}

/// Desired config of a Node (only the Targets its Plans use or where it keeps backups).
pub fn build_config(st: &State, node: &NodeRow) -> Result<ManagedConfig> {
    let plans = st.db.plans(&node.id)?;
    let kept = st.db.kept_targets(&node.id)?;
    let mut targets = Vec::new();
    for t in st.db.targets()? {
        if plans.iter().any(|p| p.target == t.name) || kept.contains(&t.name) {
            targets.push(t);
        }
    }
    Ok(ManagedConfig {
        epoch: st.db.epoch()?,
        rev: node.config_rev,
        settings: ManagedSettings {
            max_parallel_jobs: node.max_parallel_jobs.max(1),
            fallback_mail_after: Duration::from_secs(
                60 * st
                    .db
                    .setting("agent_fallback_minutes")?
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(24 * 60)
                    .max(1),
            ),
            ..Default::default()
        },
        targets,
        sources: st.db.sources(&node.id)?,
        plans,
        smtp: Some(crate::mail::load(&st.db)?).filter(|s| s.configured()),
        rclone_config: crate::rclone::content(st)?,
    })
}

/// Adopts the local config of a freshly paired agent if the server has nothing for
/// this Node yet (existing phase 1 installations).
/// Also after a migration with an empty DB ("CA only"): if the server has nothing for a
/// Node, it adopts the Node's effective config including its revision and then pushes it
/// back with its own epoch, so no Plans are lost.
///
/// `node` is the row from before this contact: if the agent was already managed then and
/// has an older revision than the server, the server has nothing because the user deleted it here.
pub(crate) fn adopt(st: &State, node: &NodeRow, s: &NodeStatus) -> Result<bool> {
    let c = &s.config;
    let nothing_there = c.plans.is_empty() && c.sources.is_empty() && (!s.managed || c.targets.is_empty());
    if nothing_there || st.db.has_items(&node.id)? {
        return Ok(false);
    }
    if node.managed && s.managed && node.config_rev > c.rev {
        return Ok(false);
    }
    for t in &s.config.targets {
        if st.db.target(&t.name)?.is_none() {
            st.db.put_target(t)?;
        }
        if !s.config.plans.iter().any(|p| p.target == t.name) {
            st.db.keep_target(&node.id, &t.name)?;
        }
    }
    for src in &s.config.sources {
        st.db.put_item(&node.id, "source", &src.name, src)?;
    }
    for p in &s.config.plans {
        st.db.put_item(&node.id, "plan", &p.name, p)?;
    }
    st.db.set_node_settings(&node.id, s.config.settings.max_parallel_jobs, node.static_addr.as_deref())?;
    if s.managed {
        // continue the agent's revision (otherwise it would reject older revisions)
        st.db.set_rev(&node.id, s.config.rev.max(1))?;
    }
    tracing::info!(
        node = %node.id,
        plans = s.config.plans.len(),
        managed = s.managed,
        "adopted Node config"
    );
    Ok(true)
}

async fn push(st: &State, conn: &mut Conn, node: &NodeRow) -> Result<()> {
    let cfg = build_config(st, node)?;
    match conn.json::<Message>(Method::PUT, "/v1/config", Some(&cfg)).await {
        Ok(m) => {
            tracing::info!(node = %node.id, rev = cfg.rev, epoch = cfg.epoch, "config pushed: {}", m.message);
            crate::alerts::clear(st, &format!("config:{}", node.id)).await;
            Ok(())
        }
        Err(e) => {
            let (status, body) = match e.downcast_ref::<HttpError>() {
                Some(h) => (h.status, h.body.clone()),
                None => return Err(e),
            };
            if status == StatusCode::CONFLICT {
                let c: ConfigConflict = serde_json::from_str(&body).context("409 without details")?;
                if c.seen_epoch > cfg.epoch {
                    // another server has taken over → fence ourselves
                    crate::replica::fence(st, c.seen_epoch).await;
                    bail!("agent knows epoch {} (server: {}); another server is active", c.seen_epoch, cfg.epoch);
                }
                // same epoch, agent has a higher revision (e.g. server DB restored): leapfrog it
                let next = c.rev.max(node.config_rev) + 1;
                st.db.set_rev(&node.id, next)?;
                let node = st.db.node(&node.id)?.context("Node disappeared")?;
                let cfg = build_config(st, &node)?;
                conn.json::<Message>(Method::PUT, "/v1/config", Some(&cfg)).await?;
                tracing::info!(node = %node.id, rev = next, "revision bumped and pushed");
                return Ok(());
            }
            // 400: the agent can't read the config, e.g. an older one that doesn't know a field
            if matches!(status, StatusCode::UNPROCESSABLE_ENTITY | StatusCode::BAD_REQUEST) {
                let mut msg: String = serde_json::from_str::<Message>(&body).map(|m| m.message).unwrap_or(body);
                if msg.contains("unknown field") {
                    msg.push_str(" – the agent is too old for this setting, update Skytender on the node");
                }
                crate::alerts::raise(
                    st,
                    &format!("config:{}", node.id),
                    "config",
                    Some(&node.id),
                    None,
                    &format!("Config rejected by {}: {msg}", node.display_name()),
                )
                .await;
                bail!("agent rejects config: {msg}");
            }
            Err(e)
        }
    }
}

/// Renew agent certificates this many days before expiry (default 60; can be changed
/// via `SKYTENDER_CERT_RENEW_DAYS` for testing).
pub fn renew_before_days() -> i64 {
    std::env::var("SKYTENDER_CERT_RENEW_DAYS").ok().and_then(|s| s.parse().ok()).unwrap_or(60)
}

/// New agent certificate: CSR from the agent (same key), signed by the CA, sent back.
async fn renew_cert(st: &State, conn: &mut Conn, node_id: &str) -> Result<String> {
    use skytender_proto::api::CertRenewal;
    let csr: CertRenewal = conn.json(Method::GET, "/v1/cert/csr", None::<&()>).await?;
    let cert = st.fleet().ca.sign_csr(&csr.pem, node_id, Role::Agent)?;
    let m: Message = conn.json(Method::PUT, "/v1/cert", Some(&CertRenewal { pem: cert })).await?;
    Ok(m.message)
}

fn record_status(st: &State, node: &str, status: &NodeStatus) -> Result<()> {
    st.db.contact_ok(node, status)?;
    crate::lock(&st.transfers).record(node, &status.agent.running, chrono::Utc::now().timestamp());
    Ok(())
}

/// One poll cycle for a paired Node.
pub async fn poll(st: &State, node_id: &str) -> Result<()> {
    let node = st.db.node(node_id)?.context("unknown Node")?;
    let mut conn = connect(st, &node, false).await?;
    let mut status: NodeStatus = conn.json(Method::GET, "/v1/status", None::<&()>).await?;
    record_status(st, &node.id, &status)?;

    let active = st.mode() == Mode::Active;
    if active {
        adopt(st, &node, &status)?;
    }
    let node = st.db.node(node_id)?.context("unknown Node")?;
    let epoch = st.db.epoch()?;
    // The rclone.conf counts too: an agent that adopted the revision while still on 0.1.x
    // (dropping the rclone.conf) reports the same revision after the update.
    let want_rclone = if active { crate::rclone::content(st)?.map(|c| crate::rclone::sha256(&c)) } else { None };
    let in_sync = |s: &NodeStatus| {
        s.managed
            && s.config.epoch == epoch
            && s.config.rev == node.config_rev
            && (!crate::rclone::agent_supports(&s.agent.version) || s.rclone_config_sha256 == want_rclone)
    };
    if !active {
        // standby/fenced: read only
    } else if node.config_rev > 0 && !in_sync(&status) {
        // a rejected push is not a connection error: alert (in push), still fetch events
        match push(st, &mut conn, &node).await {
            Ok(()) => {
                status = conn.json(Method::GET, "/v1/status", None::<&()>).await?;
                record_status(st, &node.id, &status)?;
            }
            Err(e) => tracing::warn!(node = %node.id, "config not applied: {e:#}"),
        }
    } else if node.config_rev > 0 {
        crate::alerts::clear(st, &format!("config:{}", node.id)).await;
    }

    // deliver centrally refreshed OAuth tokens (the agent reports which ones it has)
    if active
        && node.config_rev > 0
        && let Some(have) = &status.rclone_tokens
    {
        let want = crate::rclone::agent_tokens(st)?;
        if *have != crate::rclone::tokens_digest(&want) {
            let n = want.len();
            match conn.json::<Message>(Method::PUT, "/v1/rclone/tokens", Some(&RcloneTokens { tokens: want })).await {
                Ok(_) => tracing::debug!(node = %node.id, tokens = n, "OAuth tokens pushed"),
                Err(e) => tracing::warn!(node = %node.id, "OAuth tokens not applied: {e:#}"),
            }
        }
    }

    // renew the agent certificate if it expires in less than 60 days
    if active
        && let Some(until) = status.cert_not_after
        && until - chrono::Utc::now().timestamp() < renew_before_days() * 86400
    {
        match renew_cert(st, &mut conn, &node.id).await {
            Ok(m) => tracing::info!(node = %node.id, "{m}"),
            Err(e) => tracing::warn!(node = %node.id, "certificate renewal failed: {e:#}"),
        }
    }

    // secrets for the emergency kit (active server only, only on change)
    if active && !status.secrets_fingerprint.is_empty() {
        let known = st.db.secrets_fingerprint(&node.id)?;
        if known.as_deref() != Some(status.secrets_fingerprint.as_str()) {
            match conn.json::<skytender_proto::api::NodeSecrets>(Method::GET, "/v1/secrets", None::<&()>).await {
                Ok(sec) => {
                    let enc = st.fleet().vault.encrypt(&serde_json::to_vec(&sec)?);
                    st.db.put_secrets(&node.id, &status.secrets_fingerprint, &enc)?;
                    tracing::info!(node = %node.id, repos = sec.repos.len(), "emergency kit secrets updated");
                }
                Err(e) => tracing::warn!(node = %node.id, "cannot fetch secrets: {e:#}"),
            }
        }
    }

    // fetch new events
    let mut since = st.db.next_events(&node.id, &status.event_log_id, status.last_event_seq)?;
    loop {
        let evs: Vec<Event> =
            conn.json(Method::GET, &format!("/v1/events?since={since}&limit={EVENT_PAGE}"), None::<&()>).await?;
        let Some(last) = evs.last().map(|e| e.seq) else { break };
        st.db.insert_events(&node.id, &evs)?;
        since = last;
        st.db.set_event_seq(&node.id, since)?;
        if evs.len() < EVENT_PAGE {
            break;
        }
    }
    Ok(())
}

/// Snapshots of a Target on the Node (live).
pub async fn snapshots(st: &State, node: &NodeRow, target: &str) -> Result<Vec<SnapshotInfo>> {
    let mut conn = connect(st, node, false).await?;
    conn.json(Method::GET, &format!("/v1/targets/{}/snapshots", enc(target)), None::<&()>).await
}

/// restic works out what a deletion frees by reading the index and the trees of all snapshots
/// that stay; on slow storage with a cold cache that takes minutes.
const RECLAIMABLE_TIMEOUT: Duration = Duration::from_secs(900);

/// What deleting all backups of a Plan would free (dry run, changes nothing).
pub async fn reclaimable(st: &State, node: &NodeRow, target: &str, plan: &str) -> Result<Reclaimable> {
    let mut conn = connect(st, node, false).await?;
    conn.set_timeout(RECLAIMABLE_TIMEOUT);
    let path = format!("/v1/targets/{}/plans/{}/reclaimable", enc(target), enc(plan));
    conn.json(Method::GET, &path, None::<&()>).await
}

/// Has the Node delete all backups of a Plan (as a job of its own, also retried there).
pub async fn delete_backups(st: &State, node: &NodeRow, target: &str, plan: &str) -> Result<String> {
    let mut conn = connect(st, node, false).await?;
    let path = format!("/v1/targets/{}/plans/{}/delete-backups", enc(target), enc(plan));
    let m: Message = conn.json(Method::POST, &path, None::<&()>).await?;
    Ok(m.message)
}

/// One directory level of a Snapshot.
pub async fn ls(st: &State, node: &NodeRow, target: &str, snapshot: &str, path: &str) -> Result<Vec<LsEntry>> {
    let mut conn = connect(st, node, false).await?;
    conn.json(
        Method::GET,
        &format!("/v1/targets/{}/snapshots/{}/ls?path={}", enc(target), enc(snapshot), enc(path)),
        None::<&()>,
    )
    .await
}

/// Starts a Restore on the Node.
pub async fn restore(st: &State, node: &NodeRow, req: &RestoreRequest) -> Result<String> {
    let mut conn = connect(st, node, false).await?;
    let m: Message = conn.json(Method::POST, "/v1/restore", Some(req)).await?;
    Ok(m.message)
}

/// Starts a Maintenance task immediately.
pub async fn run_maintenance(st: &State, node: &NodeRow, target: &str, kind: &str) -> Result<String> {
    let mut conn = connect(st, node, false).await?;
    let m: Message =
        conn.json(Method::POST, &format!("/v1/maintenance/{}/{}/run", enc(target), enc(kind)), None::<&()>).await?;
    Ok(m.message)
}

/// Percent-encoding for path and query components.
pub fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Cancels a running job; a cancelled backup removes the data it uploaded.
pub async fn cancel_job(st: &State, node: &NodeRow, job_id: i64) -> Result<String> {
    let mut conn = connect(st, node, false).await?;
    let m: Message = conn.json(Method::POST, &format!("/v1/jobs/{job_id}/cancel"), None::<&()>).await?;
    Ok(m.message)
}

/// Starts a Plan immediately.
pub async fn run_plan(st: &State, node: &NodeRow, plan: &str) -> Result<String> {
    let mut conn = connect(st, node, false).await?;
    let m: Message = conn.json(Method::POST, &format!("/v1/plans/{}/run", enc(plan)), None::<&()>).await?;
    Ok(m.message)
}

/// Polls all paired Nodes in parallel.
pub async fn poll_all(st: &Arc<crate::AppState>) {
    let nodes = match st.db.nodes() {
        Ok(n) => n,
        Err(e) => {
            tracing::error!("reading Nodes: {e:#}");
            return;
        }
    };
    let mut set = tokio::task::JoinSet::new();
    for n in nodes.into_iter().filter(|n| n.state == NodeState::Paired) {
        let st = st.clone();
        set.spawn(async move {
            if let Err(e) = poll(&st, &n.id).await {
                let msg = format!("{e:#}");
                tracing::debug!(node = %n.id, "poll failed: {msg}");
                let _ = st.db.contact_error(&n.id, &msg);
            }
        });
    }
    while set.join_next().await.is_some() {}
    crate::lock(&st.transfers).prune(chrono::Utc::now().timestamp());
}
