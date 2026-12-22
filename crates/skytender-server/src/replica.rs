//! Server ↔ server: replication to the standby, promotion, fencing.
//!
//! The active server offers a DB snapshot on the server API (default port 8444, mTLS
//! with a fleet certificate required). The standby fetches it regularly, restores it
//! and remembers when the active server was last reachable.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use axum::extract::State as AxState;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use chrono::{TimeDelta, Utc};
use http::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use skytender_pki::identity::{Role, node_dns};
use skytender_pki::net::{Conn, Peer};

use crate::State;
use crate::role::Mode;

pub const DEFAULT_API_PORT: u16 = 8444;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplicaInfo {
    pub server_id: String,
    pub mode: Mode,
    pub epoch: u64,
}

pub fn router(st: State) -> Router {
    Router::new().route("/v1/replica/info", get(info)).route("/v1/replica/snapshot", get(snapshot)).with_state(st)
}

async fn info(AxState(st): AxState<State>) -> Json<ReplicaInfo> {
    Json(ReplicaInfo { server_id: st.fleet().server_id.clone(), mode: st.mode(), epoch: st.db.epoch().unwrap_or(1) })
}

async fn snapshot(AxState(st): AxState<State>, Extension(peer): Extension<Peer>) -> Response {
    if peer.identity.as_ref().is_none_or(|i| !i.role.is_server()) {
        return (StatusCode::UNAUTHORIZED, "fleet certificate required").into_response();
    }
    if st.mode() != Mode::Active {
        return (StatusCode::CONFLICT, "this server is not active").into_response();
    }
    let tmp = st.data.join("replica-out.tmp");
    match st.db.snapshot_bytes(&tmp) {
        Ok(bytes) => {
            tracing::debug!(peer = %peer.addr, bytes = bytes.len(), "DB snapshot sent to standby");
            ([(http::header::CONTENT_TYPE, "application/vnd.sqlite3")], bytes).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
}

async fn connect_active(st: &State) -> Result<Conn> {
    let role = st.role();
    let src = role.replica_source.clone().context("no active server configured (replica_source)")?;
    let id = role.replica_server_id.clone().context("server ID of the active server is missing")?;
    let with_port = if src.contains(':') { src } else { format!("{src}:{DEFAULT_API_PORT}") };
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(&with_port).await?.filter(|a| a.is_ipv4()).collect();
    let mut last = None;
    for a in addrs {
        match Conn::connect(a, &node_dns(&id), st.fleet().client.clone(), Duration::from_secs(5)).await {
            Ok(c) => return Ok(c),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| anyhow!("cannot resolve {with_port}")))
}

/// Fetches a snapshot from the active server and restores it.
pub async fn pull(st: &State) -> Result<ReplicaInfo> {
    let mut c = connect_active(st).await?;
    let info: ReplicaInfo = c.json(Method::GET, "/v1/replica/info", None::<&()>).await?;
    if info.mode != Mode::Active {
        bail!("source {} is not active ({})", info.server_id, info.mode.label());
    }
    let (status, bytes) = c.request(Method::GET, "/v1/replica/snapshot", None).await?;
    if !status.is_success() {
        bail!("Snapshot: HTTP {} {}", status.as_u16(), String::from_utf8_lossy(&bytes));
    }
    let file = st.data.join("replica-in.tmp");
    std::fs::write(&file, &bytes)?;
    let r = st.db.restore_from(&file);
    let _ = std::fs::remove_file(&file);
    r?;
    Ok(info)
}

/// Standby loop: replicate and monitor the active server.
pub async fn standby_loop(st: State) {
    let started = st.started_at;
    loop {
        let role = st.role();
        if role.mode != Mode::Standby {
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        }
        match pull(&st).await {
            Ok(info) => {
                *crate::lock(&st.active_seen) = Some(Utc::now());
                *crate::lock(&st.last_replica) = Some(Utc::now());
                tracing::debug!(active = %info.server_id, epoch = info.epoch, "DB replicated");
                crate::alerts::clear(&st, "server:active").await;
                crate::alerts::hand_back(&st);
            }
            Err(e) => {
                let seen = (*crate::lock(&st.active_seen)).unwrap_or(started);
                let down = Utc::now() - seen;
                tracing::warn!("replication failed ({} s without active server): {e:#}", down.num_seconds());
                if down > TimeDelta::seconds(role.active_alert_secs as i64) {
                    let msg = format!(
                        "Active server {} unreachable for {} min ({e:#}). Standby {} can replace it via promotion.",
                        role.replica_source.as_deref().unwrap_or("?"),
                        down.num_minutes(),
                        st.fleet().server_id
                    );
                    crate::alerts::raise(&st, "server:active", "server", None, None, &msg).await;
                    crate::alerts::evaluate(&st).await;
                }
            }
        }
        let wait = Duration::from_secs(role.replica_secs.max(10));
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = st.replica_poke.notified() => {}
        }
    }
}

/// Has the active server been gone too long (the standby then takes over backup alerts)?
pub fn active_down(st: &State) -> bool {
    let seen = (*crate::lock(&st.active_seen)).unwrap_or(st.started_at);
    Utc::now() - seen > TimeDelta::seconds(st.role().active_alert_secs as i64)
}

/// Makes a standby (or fenced server) the active server. Returns the new epoch.
pub async fn promote(st: &State) -> Result<u64> {
    let mut role = st.role();
    if role.mode == Mode::Active {
        bail!("this server is already active");
    }
    let epoch = st.db.epoch()?.max(role.fenced_by_epoch.unwrap_or(0)) + 1;
    crate::fleet::Fleet::reissue(&st.data, Role::Server)?;
    st.db.set_epoch(epoch)?;
    role.mode = Mode::Active;
    role.fenced_by_epoch = None;
    st.set_role(role)?;
    st.reload_fleet()?;
    // our own standby alerts live only in memory; from now on the DB applies
    crate::lock(&st.mem_alerts).clear();
    tracing::warn!(epoch, server = %st.fleet().server_id, "promotion: this server is now active");
    crate::alerts::notify_text(
        st,
        &format!("[Skytender] Server {} is now active (epoch {epoch})", st.fleet().server_id),
        "Promotion complete. The agents adopt the config of the new epoch; the old server will be rejected if it comes back.",
    )
    .await;
    st.poke.notify_one();
    Ok(epoch)
}

/// An agent knows a higher epoch → this server fences itself.
pub async fn fence(st: &State, seen_epoch: u64) {
    let mut role = st.role();
    if role.mode == Mode::Fenced {
        return;
    }
    role.mode = Mode::Fenced;
    role.fenced_by_epoch = Some(seen_epoch);
    if let Err(e) = st.set_role(role) {
        tracing::error!("saving role: {e:#}");
    }
    let msg = format!(
        "Server {} has fenced itself: agents know epoch {seen_epoch} (own: {}). Another server is active; this one stays read-only.",
        st.fleet().server_id,
        st.db.epoch().unwrap_or(0)
    );
    tracing::warn!("{msg}");
    crate::alerts::raise(st, "server:fenced", "server", None, None, &msg).await;
}
