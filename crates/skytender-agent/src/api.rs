//! Agent API (HTTPS, mTLS) for the management server.
//!
//! Access rules:
//! * `/v1/info` – anyone (no client certificate)
//! * `/v1/pair/*` – only while unpaired; client certificate required (it goes into the confirmation)
//! * Read (`status`, `events`) – role `server` or `standby`
//! * Write (`config`, `run`, `cancel`, `restore`, `delete-backups`) – role `server` only

use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use http::StatusCode;
use serde::Deserialize;
use skytender_pki::identity::Role;
use skytender_pki::net::{Peer, TlsMode};
use skytender_pki::pairing::{self, LABEL_AGENT, LABEL_SERVER, SessionKey};
use skytender_proto::api::{
    AgentInfo, LsEntry, ManagedConfig, Message, NodeStatus, PairFinishRequest, PairStartRequest, PairStartResponse,
    Reclaimable, RestoreRequest, SnapshotInfo,
};
use skytender_proto::event::Event;
use skytender_proto::status::JobKind;
use tokio::sync::{mpsc, oneshot};

use crate::control::{ControlMsg, ErrorKind, Request};
use crate::identity::Identity;
use crate::store::Store;

/// Attempts per pairing code; after that a new code is generated.
const MAX_PAIR_ATTEMPTS: u32 = 5;
const PAIR_MIN_INTERVAL: Duration = Duration::from_secs(2);
const PAIR_PENDING_TTL: Duration = Duration::from_secs(120);

pub fn os_name() -> &'static str {
    std::env::consts::OS
}

struct Pending {
    server_fp: [u8; 32],
    key: SessionKey,
    expires: Instant,
}

#[derive(Default)]
struct Attempts {
    count: u32,
    last: Option<Instant>,
}

pub struct ApiState {
    pub node_id: String,
    pub node_name: String,
    pub ctl: mpsc::Sender<ControlMsg>,
    pub store: Arc<Store>,
    pub identity: Arc<Mutex<Identity>>,
    pub tls: Arc<RwLock<TlsMode>>,
    /// Last authenticated request from a current server/standby (mail fallback).
    pub last_contact: Arc<Mutex<Option<chrono::DateTime<chrono::Utc>>>>,
    pub state_dir: std::path::PathBuf,
    pending: Mutex<Option<Pending>>,
    attempts: Mutex<Attempts>,
}

impl ApiState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        node_id: String,
        node_name: String,
        ctl: mpsc::Sender<ControlMsg>,
        store: Arc<Store>,
        identity: Arc<Mutex<Identity>>,
        tls: Arc<RwLock<TlsMode>>,
        last_contact: Arc<Mutex<Option<chrono::DateTime<chrono::Utc>>>>,
        state_dir: std::path::PathBuf,
    ) -> Arc<Self> {
        Arc::new(ApiState {
            node_id,
            node_name,
            ctl,
            store,
            identity,
            tls,
            last_contact,
            state_dir,
            pending: Mutex::new(None),
            attempts: Mutex::new(Attempts::default()),
        })
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn router(state: Arc<ApiState>) -> Router {
    Router::new()
        .route("/v1/info", get(info))
        .route("/v1/pair/start", post(pair_start))
        .route("/v1/pair/finish", post(pair_finish))
        .route("/v1/status", get(status))
        .route("/v1/events", get(events))
        .route("/v1/config", put(apply_config))
        .route("/v1/plans/{name}/run", post(run_plan))
        .route("/v1/maintenance/{target}/{kind}/run", post(run_maintenance))
        .route("/v1/jobs/{id}/cancel", post(cancel_job))
        .route("/v1/targets/{target}/snapshots", get(snapshots))
        .route("/v1/targets/{target}/snapshots/{id}/ls", get(ls))
        .route("/v1/targets/{target}/plans/{plan}/reclaimable", get(reclaimable))
        .route("/v1/targets/{target}/plans/{plan}/delete-backups", post(delete_backups))
        .route("/v1/restore", post(restore))
        .route("/v1/secrets", get(secrets))
        .route("/v1/rclone/tokens", put(rclone_tokens))
        .route("/v1/cert/csr", get(cert_csr))
        .route("/v1/cert", put(cert_install))
        .layer(axum::middleware::from_fn_with_state(state.clone(), record_contact))
        .with_state(state)
}

/// Error response `{ "message": … }`.
pub struct ApiError(StatusCode, String);

impl ApiError {
    fn new(s: StatusCode, m: impl Into<String>) -> Self {
        ApiError(s, m.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(Message { message: self.1 })).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

type ApiResult<T> = Result<T, ApiError>;

fn require(_st: &ApiState, peer: &Peer, write: bool) -> ApiResult<()> {
    check_role(peer, write)
}

/// Records the last contact from a **current** server: fleet certificate with role
/// server/standby and an epoch (header) at least as high as the known one. A demoted
/// old server doesn't count – otherwise the mail fallback would stay silent.
async fn record_contact(
    State(st): State<Arc<ApiState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let server = req.extensions().get::<Peer>().and_then(|p| p.identity.as_ref()).is_some_and(|i| i.role.is_server());
    let epoch = req.headers().get("x-cbackup-epoch").and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<u64>().ok());
    if server && epoch.is_some_and(|e| e >= crate::config::read_seen_epoch(&st.state_dir)) {
        *lock(&st.last_contact) = Some(chrono::Utc::now());
    }
    next.run(req).await
}

fn check_role(peer: &Peer, write: bool) -> ApiResult<()> {
    match &peer.identity {
        Some(id) if id.role == Role::Server => Ok(()),
        Some(id) if id.role == Role::Standby && !write => Ok(()),
        Some(id) => Err(ApiError::new(StatusCode::FORBIDDEN, format!("role '{}' is not allowed to do that", id.role))),
        None => Err(ApiError::new(StatusCode::UNAUTHORIZED, "fleet certificate required")),
    }
}

async fn send(st: &ApiState, req: Request) -> ApiResult<crate::control::Response> {
    let (tx, rx) = oneshot::channel();
    st.ctl
        .send((req, tx))
        .await
        .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "agent is shutting down"))?;
    rx.await.map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "agent is shutting down"))
}

async fn info(State(st): State<Arc<ApiState>>) -> Json<AgentInfo> {
    let id = lock(&st.identity);
    Json(AgentInfo {
        node_id: st.node_id.clone(),
        node_name: st.node_name.clone(),
        version: skytender_proto::VERSION.into(),
        os: os_name().into(),
        paired: id.paired(),
        fleet: id.fleet(),
    })
}

async fn pair_start(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<PairStartRequest>,
) -> ApiResult<Json<PairStartResponse>> {
    let server_fp = peer
        .cert_fingerprint
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "pairing requires a client certificate"))?;
    let mut id = lock(&st.identity);
    if id.paired() {
        return Err(ApiError::new(StatusCode::CONFLICT, "agent is already paired (`skytender agent unpair`)"));
    }
    {
        let mut a = lock(&st.attempts);
        if a.last.is_some_and(|t| t.elapsed() < PAIR_MIN_INTERVAL) {
            return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too fast – please wait a moment"));
        }
        a.last = Some(Instant::now());
        a.count += 1;
        if a.count > MAX_PAIR_ATTEMPTS {
            a.count = 0;
            let code = id.regenerate_code()?;
            tracing::warn!(peer = %peer.addr, "Too many pairing attempts – new pairing code: {code}");
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too many attempts – the agent generated a new pairing code (`skytender agent pairing-code`)",
            ));
        }
    }
    let code = id.code.clone().ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "no pairing code"))?;
    let peer_msg = hex::decode(&req.spake).map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "spake is not hex"))?;
    let (ex, msg) = pairing::start(&code)?;
    let key = ex.finish(&peer_msg).map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
    let agent_fp = id.cert_fingerprint()?;
    let confirm = key.confirm(LABEL_AGENT, &agent_fp, &server_fp);
    *lock(&st.pending) = Some(Pending { server_fp, key, expires: Instant::now() + PAIR_PENDING_TTL });
    tracing::info!(peer = %peer.addr, "Pairing request");
    Ok(Json(PairStartResponse {
        spake: hex::encode(msg),
        confirm: hex::encode(confirm),
        csr_pem: id.csr()?,
        node_id: st.node_id.clone(),
        node_name: st.node_name.clone(),
        os: os_name().into(),
    }))
}

async fn pair_finish(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<PairFinishRequest>,
) -> ApiResult<Json<Message>> {
    let server_fp = peer
        .cert_fingerprint
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "pairing requires a client certificate"))?;
    let pending = lock(&st.pending).take();
    let p = pending
        .filter(|p| p.server_fp == server_fp && p.expires > Instant::now())
        .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "no pending pairing for this server"))?;
    let fleet = {
        let mut id = lock(&st.identity);
        let agent_fp = id.cert_fingerprint()?;
        let tag =
            hex::decode(&req.confirm).map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "confirm is not hex"))?;
        if !p.key.verify(LABEL_SERVER, &agent_fp, &server_fp, &tag) {
            tracing::warn!(peer = %peer.addr, "Pairing confirmation failed (wrong code or man in the middle)");
            return Err(ApiError::new(StatusCode::FORBIDDEN, "confirmation failed"));
        }
        id.store_pairing(&req.ca_pem, &req.cert_pem)
            .map_err(|e| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")))?;
        *st.tls.write().unwrap_or_else(|e| e.into_inner()) = id.tls_mode()?;
        *lock(&st.attempts) = Attempts::default();
        id.fleet().unwrap_or_default()
    };
    tracing::info!(peer = %peer.addr, %fleet, "Paired with fleet");
    let _ = send(&st, Request::Paired { fleet: fleet.clone() }).await;
    Ok(Json(Message { message: format!("paired with fleet {fleet}") }))
}

async fn status(State(st): State<Arc<ApiState>>, Extension(peer): Extension<Peer>) -> ApiResult<Json<NodeStatus>> {
    require(&st, &peer, false)?;
    let r = send(&st, Request::NodeStatus).await?;
    r.node.map(|n| Json(*n)).ok_or_else(|| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "no status"))
}

#[derive(Deserialize)]
struct EventsQuery {
    #[serde(default)]
    since: i64,
    limit: Option<usize>,
}

async fn events(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    Query(q): Query<EventsQuery>,
) -> ApiResult<Json<Vec<Event>>> {
    require(&st, &peer, false)?;
    let limit = q.limit.unwrap_or(500).clamp(1, 2000);
    Ok(Json(st.store.events_since(q.since, limit)?))
}

async fn apply_config(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    body: axum::body::Bytes,
) -> Response {
    // Check the role first, only then read the body
    if let Err(e) = require(&st, &peer, true) {
        return e.into_response();
    }
    let cfg: ManagedConfig = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => {
            return ApiError::new(StatusCode::BAD_REQUEST, format!("unreadable configuration: {e}")).into_response();
        }
    };
    let r = match send(&st, Request::ApplyConfig { config: Box::new(cfg) }).await {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let msg = r.message.unwrap_or_default();
    match (r.ok, r.kind) {
        (true, _) => Json(Message { message: msg }).into_response(),
        (false, Some(ErrorKind::Conflict)) => (StatusCode::CONFLICT, Json(r.conflict)).into_response(),
        (false, Some(ErrorKind::Invalid)) => ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, msg).into_response(),
        (false, None) => ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

async fn run_plan(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    Path(name): Path<String>,
) -> ApiResult<Json<Message>> {
    require(&st, &peer, true)?;
    let r = send(&st, Request::RunNow { plans: vec![name] }).await?;
    let msg = r.message.unwrap_or_default();
    if r.ok { Ok(Json(Message { message: msg })) } else { Err(ApiError::new(StatusCode::NOT_FOUND, msg)) }
}

async fn run_maintenance(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    Path((target, kind)): Path<(String, String)>,
) -> ApiResult<Json<Message>> {
    require(&st, &peer, true)?;
    let kind: JobKind = kind.parse().map_err(|e: String| ApiError::new(StatusCode::BAD_REQUEST, e))?;
    if !kind.is_maintenance() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "only prune, check or verify"));
    }
    let r = send(&st, Request::RunNow { plans: vec![kind.task_key(&target)] }).await?;
    let msg = r.message.unwrap_or_default();
    if r.ok { Ok(Json(Message { message: msg })) } else { Err(ApiError::new(StatusCode::NOT_FOUND, msg)) }
}

/// Cancels a running job; a cancelled backup removes the data it uploaded.
async fn cancel_job(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Message>> {
    require(&st, &peer, true)?;
    tracing::info!(peer = %peer.addr, job = id, "Cancellation requested by the server");
    let r = send(&st, Request::Cancel { job_id: Some(id), plan: None }).await?;
    let msg = r.message.unwrap_or_default();
    if r.ok { Ok(Json(Message { message: msg })) } else { Err(ApiError::new(StatusCode::NOT_FOUND, msg)) }
}

async fn repo_access(st: &ApiState, target: &str) -> ApiResult<crate::control::RepoAccess> {
    let r = send(st, Request::RepoAccess { target: target.to_string() }).await?;
    r.repo.map(|b| *b).ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, r.message.unwrap_or_default()))
}

async fn snapshots(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    Path(target): Path<String>,
) -> ApiResult<Json<Vec<SnapshotInfo>>> {
    require(&st, &peer, false)?;
    let a = repo_access(&st, &target).await?;
    if !a.repo.password_file.exists() {
        return Ok(Json(vec![])); // repo never created
    }
    Ok(Json(a.tools.snapshots(&a.repo).await.map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, format!("{e:#}")))?))
}

/// What deleting all backups of a plan would free (dry run).
async fn reclaimable(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    Path((target, plan)): Path<(String, String)>,
) -> ApiResult<Json<Reclaimable>> {
    require(&st, &peer, false)?;
    let mut a = repo_access(&st, &target).await?;
    if !a.repo.password_file.exists() {
        return Ok(Json(Reclaimable::default())); // repo never created
    }
    a.repo.connections = a.repo.connections.max(2); // restic refuses prune with fewer
    Ok(Json(
        a.tools
            .reclaimable(&a.repo, &plan)
            .await
            .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, format!("{e:#}")))?,
    ))
}

/// Deletes all backups of a plan. The server has checked the admin password.
async fn delete_backups(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    Path((target, plan)): Path<(String, String)>,
) -> ApiResult<Json<Message>> {
    require(&st, &peer, true)?;
    tracing::warn!(peer = %peer.addr, %target, %plan, "Deletion of all backups of a plan requested by the server");
    let r = send(&st, Request::DeleteBackups { plan, target }).await?;
    let msg = r.message.unwrap_or_default();
    if r.ok { Ok(Json(Message { message: msg })) } else { Err(ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, msg)) }
}

#[derive(Deserialize)]
struct LsQuery {
    path: Option<String>,
}

async fn ls(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    Path((target, id)): Path<(String, String)>,
    Query(q): Query<LsQuery>,
) -> ApiResult<Json<Vec<LsEntry>>> {
    require(&st, &peer, false)?;
    if !id.chars().all(|c| c.is_ascii_hexdigit()) || id.len() < 8 {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid snapshot ID"));
    }
    let a = repo_access(&st, &target).await?;
    let path = q.path.unwrap_or_else(|| "/".into());
    Ok(Json(
        a.tools.ls(&a.repo, &id, &path).await.map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, format!("{e:#}")))?,
    ))
}

async fn restore(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Message>> {
    require(&st, &peer, true)?;
    let req: RestoreRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("unreadable request: {e}")))?;
    if !req.snapshot.chars().all(|c| c.is_ascii_hexdigit()) || req.snapshot.len() < 8 {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid snapshot ID"));
    }
    if req.include.is_empty() || req.include.iter().any(|p| !p.starts_with('/') || p.split('/').any(|c| c == "..")) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "paths must be absolute (no '..')"));
    }
    if !skytender_proto::api::OVERWRITE_MODES.contains(&req.overwrite.as_str()) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "unknown overwrite mode"));
    }
    if let Some(d) = req.destination.as_deref().filter(|d| !d.trim().is_empty())
        && !d.starts_with('/')
    {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "destination path must be absolute"));
    }
    tracing::info!(peer = %peer.addr, target = %req.target, snapshot = %req.snapshot, "Restore requested");
    let r = send(&st, Request::Restore { request: Box::new(req) }).await?;
    let msg = r.message.unwrap_or_default();
    if r.ok { Ok(Json(Message { message: msg })) } else { Err(ApiError::new(StatusCode::NOT_FOUND, msg)) }
}

async fn secrets(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
) -> ApiResult<Json<skytender_proto::api::NodeSecrets>> {
    // only the active server (role server), not the standby
    require(&st, &peer, true)?;
    let r = send(&st, Request::Secrets).await?;
    tracing::info!(peer = %peer.addr, "Secrets fetched for the emergency kit");
    r.secrets.map(|s| Json(*s)).ok_or_else(|| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "no secrets"))
}

async fn rclone_tokens(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Message>> {
    // Check the role first, only then read the body
    require(&st, &peer, true)?;
    let req: skytender_proto::api::RcloneTokens = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("unreadable tokens: {e}")))?;
    let r = send(&st, Request::RcloneTokens { tokens: req.tokens }).await?;
    let msg = r.message.unwrap_or_default();
    if r.ok { Ok(Json(Message { message: msg })) } else { Err(ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, msg)) }
}

async fn cert_csr(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
) -> ApiResult<Json<skytender_proto::api::CertRenewal>> {
    require(&st, &peer, true)?;
    Ok(Json(skytender_proto::api::CertRenewal { pem: lock(&st.identity).csr()? }))
}

async fn cert_install(
    State(st): State<Arc<ApiState>>,
    Extension(peer): Extension<Peer>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Message>> {
    require(&st, &peer, true)?;
    let c: skytender_proto::api::CertRenewal =
        serde_json::from_slice(&body).map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
    let mut id = lock(&st.identity);
    id.store_renewed(&c.pem).map_err(|e| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")))?;
    *st.tls.write().unwrap_or_else(|e| e.into_inner()) = id.tls_mode()?;
    let until =
        id.cert_not_after().and_then(|t| chrono::DateTime::from_timestamp(t, 0)).map(|t| t.date_naive().to_string());
    tracing::info!(peer = %peer.addr, until = until.as_deref().unwrap_or("?"), "Certificate renewed");
    Ok(Json(Message { message: format!("certificate renewed, valid until {}", until.unwrap_or_default()) }))
}
