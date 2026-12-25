//! Skytender management server.
//!
//! * [`fleet`]   – fleet CA, certificates, vault key
//! * [`db`]      – SQLite: Nodes, Targets/Sources/Plans, events, jobs, alerts, secrets
//! * [`agents`]  – Pairing, fetching status/events, pushing config, collecting secrets
//! * [`alerts`]  – evaluating and reporting alerts, [`mail`] – SMTP
//! * [`role`], [`replica`] – active/standby/fenced, replication, promotion, fencing
//! * [`bundle`]  – Fleet bundle (migration, standby), [`kit`] – emergency kit
//! * [`rclone`]  – central rclone.conf (upload, vault, distribution to the agents)
//! * [`web`]     – web UI (axum + askama + htmx), [`auth`] – admin login

pub mod agents;
pub mod alerts;
pub mod auth;
pub mod bundle;
pub mod db;
pub mod fleet;
pub mod kit;
pub mod mail;
pub mod rclone;
pub mod replica;
pub mod role;
mod transfers;
pub mod web;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use skytender_pki::discovery::{self, BrowseEvent};
use skytender_pki::net::TlsMode;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Notify;

use crate::db::{Db, NodeState};
use crate::fleet::Fleet;
use crate::role::{Mode, RoleFile};

/// Poll interval for paired agents.
const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// After this long without a status update, activity is no longer live.
const ONLINE_SECS: i64 = 120;

/// Deletes runs and events older than the `history_days` setting (see [`Db::prune_history`]).
/// A standby leaves its copy alone: it gets the database from the active server.
fn prune_history(st: &State) {
    if st.mode() != Mode::Active {
        return;
    }
    let days = match st.db.setting(db::HISTORY_DAYS_KEY) {
        Ok(v) => v.and_then(|d| d.parse().ok()).unwrap_or(db::DEFAULT_HISTORY_DAYS),
        Err(e) => return tracing::error!("reading history setting: {e:#}"),
    };
    if days == 0 {
        return;
    }
    match st.db.prune_history(Utc::now() - chrono::Duration::days(days.into())) {
        Ok((0, 0)) => {}
        Ok((runs, events)) => tracing::info!("history: deleted {runs} runs and {events} events older than {days} days"),
        Err(e) => tracing::error!("deleting old history: {e:#}"),
    }
}

pub struct AppState {
    pub data: PathBuf,
    pub db: Db,
    fleet: RwLock<Arc<Fleet>>,
    /// TLS for the web UI and the server API (rebuilt when certificates change).
    tls: RwLock<(Arc<rustls::ServerConfig>, Arc<rustls::ServerConfig>)>,
    role: RwLock<RoleFile>,
    /// Wakes the poll loop immediately (new Node, config change).
    pub poke: Notify,
    /// Wakes replication immediately (standby).
    pub replica_poke: Notify,
    pub sessions: auth::Sessions,
    transfers: Mutex<transfers::Transfers>,
    /// Alerts outside active mode (the DB is overwritten on a standby).
    pub mem_alerts: Mutex<HashMap<String, db::Alert>>,
    /// Standby: active server last reached / last replication.
    pub active_seen: Mutex<Option<DateTime<Utc>>>,
    pub last_replica: Mutex<Option<DateTime<Utc>>>,
    pub started_at: DateTime<Utc>,
}

pub type State = Arc<AppState>;

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl AppState {
    pub fn fleet(&self) -> Arc<Fleet> {
        self.fleet.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn reload_fleet(&self) -> Result<()> {
        let f = Arc::new(Fleet::load(&self.data)?);
        let tls = build_tls(&f)?;
        *self.fleet.write().unwrap_or_else(|e| e.into_inner()) = f;
        *self.tls.write().unwrap_or_else(|e| e.into_inner()) = tls;
        Ok(())
    }

    pub fn web_tls(&self) -> Arc<rustls::ServerConfig> {
        self.tls.read().unwrap_or_else(|e| e.into_inner()).0.clone()
    }

    pub fn api_tls(&self) -> Arc<rustls::ServerConfig> {
        self.tls.read().unwrap_or_else(|e| e.into_inner()).1.clone()
    }

    pub fn role(&self) -> RoleFile {
        self.role.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn mode(&self) -> Mode {
        self.role.read().unwrap_or_else(|e| e.into_inner()).mode
    }

    pub fn set_role(&self, r: RoleFile) -> Result<()> {
        r.save(&self.data)?;
        *self.role.write().unwrap_or_else(|e| e.into_inner()) = r;
        Ok(())
    }
}

pub fn default_data_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("SKYTENDER_SERVER_DATA") {
        return PathBuf::from(p);
    }
    if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/skytender-server")
    } else {
        PathBuf::from("/var/lib/skytender-server")
    }
}

pub fn db_path(data: &Path) -> PathBuf {
    data.join("server.db")
}

/// New installation: fleet CA, certificates, database, admin password.
/// Returns the generated admin password.
pub fn init(data: &Path, name: &str) -> Result<String> {
    Fleet::init(data, name)?;
    let db = Db::open(&db_path(data))?;
    db.set_setting("epoch", "1")?;
    db.set_setting("server_name", name)?;
    let pw = auth::generate_password();
    db.set_setting("admin_hash", &auth::hash_password(&pw)?)?;
    Ok(pw)
}

pub fn set_password(data: &Path, pw: &str) -> Result<()> {
    if pw.chars().count() < 10 {
        bail!("password must be at least 10 characters");
    }
    let db = Db::open(&db_path(data))?;
    db.set_setting("admin_hash", &auth::hash_password(pw)?)
}

fn build_tls(f: &Fleet) -> Result<(Arc<rustls::ServerConfig>, Arc<rustls::ServerConfig>)> {
    Ok((Arc::new(skytender_pki::tls::web_server(&f.web_cert, &f.web_key)?), Arc::new(f.server_api_tls()?)))
}

/// State without a running server (for CLI commands such as promotion, bundle, emergency kit).
pub fn open_state(data: &Path) -> Result<State> {
    let fleet = Fleet::load(data)?;
    let db = Db::open(&db_path(data))?;
    let tls = build_tls(&fleet)?;
    Ok(Arc::new(AppState {
        data: data.to_path_buf(),
        db,
        fleet: RwLock::new(Arc::new(fleet)),
        tls: RwLock::new(tls),
        role: RwLock::new(RoleFile::load(data)?),
        poke: Notify::new(),
        replica_poke: Notify::new(),
        sessions: auth::Sessions::default(),
        transfers: Mutex::default(),
        mem_alerts: Mutex::new(HashMap::new()),
        active_seen: Mutex::new(None),
        last_replica: Mutex::new(None),
        started_at: Utc::now(),
    }))
}

/// Runs the server in the foreground.
pub async fn run(data: PathBuf, listen: SocketAddr, api_listen: SocketAddr) -> Result<()> {
    if Fleet::ensure_fresh(&data)? {
        tracing::info!("certificates renewed at startup");
    }
    let st = open_state(&data)?;
    if st.db.setting("admin_hash")?.is_none() {
        bail!("no admin password; run `skytender server init` or `skytender server set-password`");
    }
    let fleet = st.fleet();
    tracing::info!(
        server = %fleet.server_id,
        fleet = %fleet.fingerprint(),
        epoch = st.db.epoch()?,
        mode = st.mode().label(),
        "skytender server {} starting",
        skytender_proto::VERSION
    );
    if fleet.role == skytender_pki::Role::Standby && st.mode() == Mode::Active {
        bail!("certificate has role standby but role.json says active; run `skytender server promote`");
    }

    // mDNS discovery
    let (_mdns, rx) = discovery::browse()?;
    {
        let st = st.clone();
        let handle = tokio::runtime::Handle::current();
        std::thread::Builder::new().name("discovery".into()).spawn(move || {
            while let Ok(ev) = rx.recv() {
                if let BrowseEvent::Resolved(f) = ev {
                    let our = st.fleet().fingerprint();
                    match st.db.upsert_discovered(&f, &our) {
                        Ok(state) => {
                            tracing::info!(
                                node = %f.announcement.id,
                                name = %f.announcement.name,
                                addrs = ?f.addrs,
                                state = state.as_str(),
                                "agent found"
                            );
                            if state == NodeState::Paired {
                                let st = st.clone();
                                handle.spawn(async move { st.poke.notify_one() });
                            }
                        }
                        Err(e) => tracing::error!("saving Node: {e:#}"),
                    }
                }
            }
        })?;
    }

    // poll loop (active: manage; standby/fenced: read only)
    {
        let st = st.clone();
        tokio::spawn(async move {
            loop {
                agents::poll_all(&st).await;
                alerts::evaluate(&st).await;
                tokio::select! {
                    _ = tokio::time::sleep(POLL_INTERVAL) => {}
                    _ = st.poke.notified() => {}
                }
            }
        });
    }
    tokio::spawn(replica::standby_loop(st.clone()));

    // delete old run history (active only), hourly
    {
        let st = st.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                prune_history(&st);
                tokio::time::sleep(Duration::from_secs(3600 - 60)).await;
            }
        });
    }

    // refresh OAuth tokens of the central rclone.conf in time (active only)
    {
        let st = st.clone();
        tokio::spawn(async move {
            if let Err(e) = rclone::migrate(&st).await {
                tracing::error!("adopting rclone tokens: {e:#}");
            }
            loop {
                if rclone::refresh_due(&st).await {
                    st.poke.notify_one();
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        });
    }

    // check our own certificates daily
    {
        let st = st.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
                match Fleet::ensure_fresh(&st.data) {
                    Ok(true) => {
                        if let Err(e) = st.reload_fleet() {
                            tracing::error!("reloading certificates: {e:#}");
                        }
                    }
                    Ok(false) => {}
                    Err(e) => tracing::error!("certificate check: {e:#}"),
                }
            }
        });
    }

    // server API (replication), mTLS required
    let l = tokio::net::TcpListener::bind(api_listen)
        .await
        .with_context(|| format!("binding server API to {api_listen}"))?;
    let api_st = st.clone();
    let api_tls: skytender_pki::net::TlsSource = Arc::new(move || TlsMode { config: api_st.api_tls(), trusted: true });
    tokio::spawn(skytender_pki::net::serve(l, api_tls, replica::router(st.clone())));
    tracing::info!("server API (replication): https://{api_listen}");

    // web UI
    let l = tokio::net::TcpListener::bind(listen).await.with_context(|| format!("binding web UI to {listen}"))?;
    let web_st = st.clone();
    let web_tls: skytender_pki::net::TlsSource = Arc::new(move || TlsMode { config: web_st.web_tls(), trusted: false });
    tokio::spawn(skytender_pki::net::serve(l, web_tls, web::router(st.clone())));
    tracing::info!("web UI: https://{listen} (CA certificate at /ca.pem)");

    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    tracing::info!("server shutting down");
    Ok(())
}
