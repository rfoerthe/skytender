//! Server database (SQLite).
//!
//! Targets, Sources and Plans are stored as JSON of the proto types, exactly in the
//! form in which they are sent to the agents.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde::Serialize;
use serde::de::DeserializeOwned;
use skytender_pki::discovery::{Found, UNPAIRED};
use skytender_proto::api::NodeStatus;
use skytender_proto::config::{Plan, Source, Target};
use skytender_proto::event::{Event, EventKind};
use skytender_proto::status::{JobRecord, JobStatus};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS nodes (
    id                TEXT PRIMARY KEY,
    name              TEXT NOT NULL DEFAULT '',
    os                TEXT NOT NULL DEFAULT '',
    version           TEXT NOT NULL DEFAULT '',
    state             TEXT NOT NULL,
    fleet             TEXT NOT NULL DEFAULT '',
    addrs             TEXT NOT NULL DEFAULT '[]',
    port              INTEGER NOT NULL DEFAULT 7443,
    static_addr       TEXT,
    last_seen         TEXT,
    last_contact      TEXT,
    last_error        TEXT,
    config_rev        INTEGER NOT NULL DEFAULT 0,
    applied_rev       INTEGER NOT NULL DEFAULT 0,
    applied_epoch     INTEGER NOT NULL DEFAULT 0,
    managed           INTEGER NOT NULL DEFAULT 0,
    max_parallel_jobs INTEGER NOT NULL DEFAULT 1,
    event_seq         INTEGER NOT NULL DEFAULT 0,
    status            TEXT,
    paired_at         TEXT
);
CREATE TABLE IF NOT EXISTS targets (name TEXT PRIMARY KEY, body TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS items (
    node_id TEXT NOT NULL, kind TEXT NOT NULL, name TEXT NOT NULL, body TEXT NOT NULL,
    PRIMARY KEY (node_id, kind, name)
);
CREATE TABLE IF NOT EXISTS absences (
    node_id TEXT NOT NULL, gone TEXT NOT NULL, back TEXT NOT NULL,
    PRIMARY KEY (node_id, gone)
);
CREATE TABLE IF NOT EXISTS plan_since (
    node_id TEXT NOT NULL, plan TEXT NOT NULL, since TEXT NOT NULL,
    PRIMARY KEY (node_id, plan)
);
CREATE TABLE IF NOT EXISTS jobs (
    node_id TEXT NOT NULL, id INTEGER NOT NULL, plan TEXT NOT NULL, status TEXT NOT NULL,
    started_at TEXT NOT NULL, body TEXT NOT NULL,
    PRIMARY KEY (node_id, id)
);
CREATE INDEX IF NOT EXISTS jobs_started ON jobs(node_id, started_at);
CREATE TABLE IF NOT EXISTS events (
    node_id TEXT NOT NULL, seq INTEGER NOT NULL, ts TEXT NOT NULL, kind TEXT NOT NULL, body TEXT NOT NULL,
    PRIMARY KEY (node_id, seq)
);
CREATE TABLE IF NOT EXISTS event_logs (
    node_id TEXT PRIMARY KEY, log_id TEXT NOT NULL, seq_base INTEGER NOT NULL, job_base INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS alerts (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    key        TEXT NOT NULL,
    kind       TEXT NOT NULL,
    node_id    TEXT,
    plan       TEXT,
    message    TEXT NOT NULL,
    raised_at  TEXT NOT NULL,
    cleared_at TEXT,
    notified   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS alerts_open ON alerts(key, cleared_at);
CREATE TABLE IF NOT EXISTS secrets (
    node_id     TEXT PRIMARY KEY,
    fingerprint TEXT NOT NULL,
    body        BLOB NOT NULL,
    updated_at  TEXT NOT NULL
);
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeState {
    /// Unpaired, waiting for approval.
    Pending,
    Paired,
    /// Belongs to a different fleet.
    Foreign,
}

impl NodeState {
    pub fn as_str(self) -> &'static str {
        match self {
            NodeState::Pending => "pending",
            NodeState::Paired => "paired",
            NodeState::Foreign => "foreign",
        }
    }
    fn parse(s: &str) -> Self {
        match s {
            "paired" => NodeState::Paired,
            "foreign" => NodeState::Foreign,
            _ => NodeState::Pending,
        }
    }
}

#[derive(Clone, Debug)]
pub struct NodeRow {
    pub id: String,
    pub name: String,
    pub os: String,
    pub version: String,
    pub state: NodeState,
    pub fleet: String,
    pub addrs: Vec<String>,
    pub port: u16,
    pub static_addr: Option<String>,
    pub last_seen: Option<DateTime<Utc>>,
    pub last_contact: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub config_rev: u64,
    pub applied_rev: u64,
    pub applied_epoch: u64,
    pub managed: bool,
    pub max_parallel_jobs: usize,
    pub event_seq: i64,
    pub status: Option<NodeStatus>,
    pub paired_at: Option<DateTime<Utc>>,
}

impl NodeRow {
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() { &self.id } else { &self.name }
    }
}

/// (Node ID, encrypted secrets, collected at).
pub type StoredSecret = (String, Vec<u8>, DateTime<Utc>);

#[derive(Clone, Debug)]
pub struct Alert {
    pub id: i64,
    pub key: String,
    pub kind: String,
    pub node_id: Option<String>,
    pub plan: Option<String>,
    pub message: String,
    pub raised_at: DateTime<Utc>,
    pub cleared_at: Option<DateTime<Utc>>,
}

/// The runs left over from a target that no longer exists, see [`Db::former_targets`].
#[derive(Clone, Debug, PartialEq)]
pub struct FormerTarget {
    pub name: String,
    /// IDs of the Nodes with runs on it.
    pub nodes: Vec<String>,
    pub runs: usize,
    /// Start of the newest run.
    pub last_run: Option<DateTime<Utc>>,
}

/// A Node not reached for this long was offline (shorter gaps, such as a reboot, don't count).
const ABSENCE: TimeDelta = TimeDelta::minutes(10);

/// Item kind of a target that a Node keeps without a plan, see [`Db::keep_target`].
const KEPT_TARGET: &str = "kept_target";

pub struct Db {
    conn: Mutex<Connection>,
}

fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Which events [`Db::events_page`] returns.
#[derive(Clone, Debug, Default)]
pub struct EventFilter {
    /// Only events older than this sequence number (the next page down).
    pub before: Option<i64>,
    /// Only events newer than this sequence number (what arrived since the last refresh).
    pub after: Option<i64>,
    /// Include run starts and ends (`job_started`, `job_finished`); "Recent runs" lists them too.
    pub runs: bool,
}

/// Setting `history_days`: runs and events older than this are deleted (0 = keep everything).
pub const HISTORY_DAYS_KEY: &str = "history_days";
pub const DEFAULT_HISTORY_DAYS: u32 = 180;

/// Which of a Node's runs "Recent runs" lists. The default lists all of them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunFilter {
    /// Job statuses as stored (`"failed"`, …); empty = any.
    pub statuses: Vec<&'static str>,
    /// Plan or task key (`home`, `prune:pcloud`), or [`restore_filter_key`] for the restores
    /// from one target.
    pub plan: Option<String>,
    /// Trigger as stored (`"catch_up"`, …).
    pub trigger: Option<&'static str>,
    pub since: Option<DateTime<Utc>>,
    /// Leave out successful backups that found no new or changed files.
    pub hide_unchanged: bool,
    /// Free text: run number, start of a snapshot ID, plan, target, error or result text.
    pub text: Option<String>,
}

/// A successful backup that found nothing new or changed. Records without file counts
/// (older agents) don't count as unchanged, nor do runs started by hand ("Back up now"):
/// whoever started one wants to see its result.
const UNCHANGED: &str = "COALESCE(status = 'success' AND COALESCE(json_extract(body, '$.kind'), 'backup') = 'backup' \
    AND json_extract(body, '$.files_new') = 0 AND json_extract(body, '$.files_changed') = 0 \
    AND json_extract(body, '$.trigger') != 'manual', 0)";

/// Restores are stored under a key of their own each (`restore:1`, `restore:2`, … – the
/// agent counts from 1 again after a restart), so the plan filter picks them by target.
const RESTORE_FILTER_PREFIX: &str = "restore@";

/// Plan filter key for the restores from `target`.
pub fn restore_filter_key(target: &str) -> String {
    format!("{RESTORE_FILTER_PREFIX}{target}")
}

impl RunFilter {
    /// WHERE condition and its positional arguments.
    fn sql(&self, node: &str) -> (String, Vec<Value>) {
        let mut w = vec!["node_id = ?".to_string()];
        let mut a = vec![Value::Text(node.into())];
        if !self.statuses.is_empty() {
            w.push(format!("status IN ({})", vec!["?"; self.statuses.len()].join(", ")));
            a.extend(self.statuses.iter().map(|s| Value::Text(s.to_string())));
        }
        if let Some(p) = &self.plan {
            if let Some(target) = p.strip_prefix(RESTORE_FILTER_PREFIX) {
                w.push(
                    "json_extract(body, '$.kind') = 'restore' AND COALESCE(json_extract(body, '$.target'), '') = ?"
                        .into(),
                );
                a.push(Value::Text(target.into()));
            } else {
                w.push("plan = ?".into());
                a.push(Value::Text(p.clone()));
            }
        }
        if let Some(t) = self.trigger {
            w.push("json_extract(body, '$.trigger') = ?".into());
            a.push(Value::Text(t.into()));
        }
        if let Some(t) = self.since {
            w.push("started_at >= ?".into());
            a.push(Value::Text(ts(t)));
        }
        if self.hide_unchanged {
            w.push(format!("NOT {UNCHANGED}"));
        }
        if let Some(q) = self.text.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
            // LIKE is case-insensitive for ASCII; snapshot IDs match from their start.
            let like = Value::Text(format!("%{}%", like_escape(q)));
            w.push(
                r"(CAST(id AS TEXT) = ? OR json_extract(body, '$.snapshot_id') LIKE ? ESCAPE '\'
                  OR plan LIKE ? ESCAPE '\' OR json_extract(body, '$.target') LIKE ? ESCAPE '\'
                  OR json_extract(body, '$.error') LIKE ? ESCAPE '\' OR json_extract(body, '$.detail') LIKE ? ESCAPE '\')"
                    .into(),
            );
            a.push(Value::Text(q.trim_start_matches('#').into()));
            a.push(Value::Text(format!("{}%", like_escape(q))));
            a.extend(std::iter::repeat_n(like, 4));
        }
        (w.join(" AND "), a)
    }
}

fn like_escape(s: &str) -> String {
    s.replace('\\', r"\\").replace('%', r"\%").replace('_', r"\_")
}

fn parse_ts(s: Option<String>) -> Option<DateTime<Utc>> {
    s.and_then(|s| DateTime::parse_from_rfc3339(&s).ok()).map(|t| t.with_timezone(&Utc))
}

fn from_json<T: DeserializeOwned>(s: &str) -> rusqlite::Result<T> {
    serde_json::from_str(s)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e)))
}

fn node_from_row(r: &Row<'_>) -> rusqlite::Result<NodeRow> {
    let status: Option<String> = r.get("status")?;
    Ok(NodeRow {
        id: r.get("id")?,
        name: r.get("name")?,
        os: r.get("os")?,
        version: r.get("version")?,
        state: NodeState::parse(&r.get::<_, String>("state")?),
        fleet: r.get("fleet")?,
        addrs: from_json(&r.get::<_, String>("addrs")?)?,
        port: r.get("port")?,
        static_addr: r.get("static_addr")?,
        last_seen: parse_ts(r.get("last_seen")?),
        last_contact: parse_ts(r.get("last_contact")?),
        last_error: r.get("last_error")?,
        config_rev: r.get::<_, i64>("config_rev")? as u64,
        applied_rev: r.get::<_, i64>("applied_rev")? as u64,
        applied_epoch: r.get::<_, i64>("applied_epoch")? as u64,
        managed: r.get("managed")?,
        max_parallel_jobs: r.get::<_, i64>("max_parallel_jobs")? as usize,
        event_seq: r.get("event_seq")?,
        // status from older agent versions must not break the display
        status: status.and_then(|s| serde_json::from_str(&s).ok()),
        paired_at: parse_ts(r.get("paired_at")?),
    })
}

fn alert_from_row(r: &Row<'_>) -> rusqlite::Result<Alert> {
    Ok(Alert {
        id: r.get("id")?,
        key: r.get("key")?,
        kind: r.get("kind")?,
        node_id: r.get("node_id")?,
        plan: r.get("plan")?,
        message: r.get("message")?,
        raised_at: parse_ts(r.get("raised_at")?).unwrap_or_default(),
        cleared_at: parse_ts(r.get("cleared_at")?),
    })
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening database {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        Ok(Db { conn: Mutex::new(conn) })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Db { conn: Mutex::new(conn) })
    }

    fn c(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ------------------------------------------------------------ Settings

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self.c().query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0)).optional()?)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.c().execute(
            "INSERT INTO settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        self.c().execute("DELETE FROM settings WHERE key = ?1", [key])?;
        Ok(())
    }

    pub fn epoch(&self) -> Result<u64> {
        Ok(self.setting("epoch")?.and_then(|s| s.parse().ok()).unwrap_or(1))
    }

    pub fn set_epoch(&self, epoch: u64) -> Result<()> {
        self.set_setting("epoch", &epoch.to_string())
    }

    // ------------------------------------------------------------ Replication

    /// Consistent copy of the database (`VACUUM INTO`) as bytes.
    pub fn snapshot_bytes(&self, tmp: &Path) -> Result<Vec<u8>> {
        let _ = std::fs::remove_file(tmp);
        self.c().execute("VACUUM INTO ?1", [tmp.display().to_string()])?;
        let bytes = std::fs::read(tmp).context("reading DB snapshot")?;
        let _ = std::fs::remove_file(tmp);
        Ok(bytes)
    }

    /// Replaces the contents of this database with a snapshot file (standby).
    pub fn restore_from(&self, file: &Path) -> Result<()> {
        let mut c = self.c();
        c.restore(rusqlite::MAIN_DB, file, None::<fn(rusqlite::backup::Progress)>).context("restoring DB snapshot")?;
        c.execute_batch(SCHEMA)?;
        Ok(())
    }

    // ------------------------------------------------------------ Secrets (vault)

    pub fn secrets_fingerprint(&self, node: &str) -> Result<Option<String>> {
        Ok(self.c().query_row("SELECT fingerprint FROM secrets WHERE node_id = ?1", [node], |r| r.get(0)).optional()?)
    }

    pub fn put_secrets(&self, node: &str, fingerprint: &str, encrypted: &[u8]) -> Result<()> {
        self.c().execute(
            "INSERT INTO secrets(node_id, fingerprint, body, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(node_id) DO UPDATE SET fingerprint = excluded.fingerprint, body = excluded.body,
                 updated_at = excluded.updated_at",
            params![node, fingerprint, encrypted, ts(Utc::now())],
        )?;
        Ok(())
    }

    /// Encrypted secrets of one node, if collected.
    pub fn secrets(&self, node: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.c().query_row("SELECT body FROM secrets WHERE node_id = ?1", [node], |r| r.get(0)).optional()?)
    }

    /// (Node ID, encrypted contents, timestamp) of all collected secrets.
    pub fn all_secrets(&self) -> Result<Vec<StoredSecret>> {
        let c = self.c();
        let mut st = c.prepare("SELECT node_id, body, updated_at FROM secrets ORDER BY node_id")?;
        let rows = st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?, parse_ts(r.get(2)?).unwrap_or_default()))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ------------------------------------------------------------ Nodes

    pub fn nodes(&self) -> Result<Vec<NodeRow>> {
        let c = self.c();
        let mut st = c.prepare("SELECT * FROM nodes ORDER BY state, name, id")?;
        let rows = st.query_map([], node_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn node(&self, id: &str) -> Result<Option<NodeRow>> {
        Ok(self.c().query_row("SELECT * FROM nodes WHERE id = ?1", [id], node_from_row).optional()?)
    }

    /// Records the result of an mDNS resolution. Returns the Node's state.
    pub fn upsert_discovered(&self, f: &Found, our_fleet: &str) -> Result<NodeState> {
        let a = &f.announcement;
        let existing = self.node(&a.id)?;
        let state = if a.fleet == our_fleet {
            NodeState::Paired
        } else if a.fleet == UNPAIRED {
            NodeState::Pending
        } else {
            NodeState::Foreign
        };
        let addrs: Vec<String> = f.addrs.iter().map(|ip| ip.to_string()).collect();
        let now = ts(Utc::now());
        let c = self.c();
        c.execute(
            "INSERT INTO nodes(id, name, os, version, state, fleet, addrs, port, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, os = excluded.os, version = excluded.version,
                 state = excluded.state, fleet = excluded.fleet, addrs = excluded.addrs, port = excluded.port,
                 last_seen = excluded.last_seen",
            params![
                a.id,
                a.name,
                a.os,
                a.version,
                state.as_str(),
                a.fleet,
                serde_json::to_string(&addrs)?,
                a.port,
                now
            ],
        )?;
        if state == NodeState::Paired && existing.as_ref().is_none_or(|n| n.paired_at.is_none()) {
            c.execute("UPDATE nodes SET paired_at = ?2 WHERE id = ?1", params![a.id, now])?;
        }
        Ok(state)
    }

    pub fn set_paired(&self, id: &str, name: &str, os: &str, fleet: &str) -> Result<()> {
        self.c().execute(
            "UPDATE nodes SET state = 'paired', name = ?2, os = ?3, fleet = ?4, paired_at = ?5 WHERE id = ?1",
            params![id, name, os, fleet, ts(Utc::now())],
        )?;
        Ok(())
    }

    pub fn contact_ok(&self, id: &str, s: &NodeStatus) -> Result<()> {
        let now = Utc::now();
        let c = self.c();
        // back after an absence? (older ones no longer matter to any Plan)
        c.execute(
            "INSERT OR IGNORE INTO absences(node_id, gone, back)
             SELECT id, last_contact, ?2 FROM nodes WHERE id = ?1 AND last_contact < ?3",
            [id, &ts(now), &ts(now - ABSENCE)],
        )?;
        c.execute("DELETE FROM absences WHERE node_id = ?1 AND back < ?2", [id, &ts(now - TimeDelta::days(60))])?;
        c.execute(
            "UPDATE nodes SET last_contact = ?2, last_error = NULL, status = ?3, name = ?4, version = ?5,
                 applied_rev = ?6, applied_epoch = ?7, managed = ?8
             WHERE id = ?1",
            params![
                id,
                ts(now),
                serde_json::to_string(s)?,
                s.agent.node_name,
                s.agent.version,
                s.config.rev as i64,
                s.config.epoch as i64,
                s.managed
            ],
        )?;
        Ok(())
    }

    /// When the Node was offline (from, until), oldest first. An absence that hasn't ended isn't listed.
    pub fn absences(&self, id: &str) -> Result<Vec<(DateTime<Utc>, DateTime<Utc>)>> {
        let c = self.c();
        let mut q = c.prepare("SELECT gone, back FROM absences WHERE node_id = ?1 ORDER BY gone")?;
        let rows = q.query_map([id], |r| Ok((parse_ts(r.get(0)?), parse_ts(r.get(1)?))))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?.into_iter().filter_map(|(a, b)| Some((a?, b?))).collect())
    }

    pub fn contact_error(&self, id: &str, err: &str) -> Result<()> {
        self.c().execute("UPDATE nodes SET last_error = ?2 WHERE id = ?1", params![id, err])?;
        Ok(())
    }

    pub fn set_event_seq(&self, id: &str, seq: i64) -> Result<()> {
        self.c().execute("UPDATE nodes SET event_seq = ?2 WHERE id = ?1", params![id, seq])?;
        Ok(())
    }

    pub fn bump_rev(&self, id: &str) -> Result<()> {
        self.c().execute("UPDATE nodes SET config_rev = config_rev + 1 WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Bumps the revision of all paired Nodes (e.g. new SMTP settings).
    pub fn bump_all_paired(&self) -> Result<()> {
        self.c()
            .execute("UPDATE nodes SET config_rev = config_rev + 1 WHERE state = 'paired' AND config_rev > 0", [])?;
        Ok(())
    }

    /// Bumps the revision of all Nodes whose Plans use the Target or that keep backups there.
    pub fn bump_revs_for_target(&self, target: &str) -> Result<()> {
        let mut nodes: Vec<String> =
            self.all_plans()?.into_iter().filter(|(_, p)| p.target == target).map(|(n, _)| n).collect();
        nodes.extend(self.target_keepers(target)?);
        nodes.sort();
        nodes.dedup();
        for n in nodes {
            self.bump_rev(&n)?;
        }
        Ok(())
    }

    pub fn set_rev(&self, id: &str, rev: u64) -> Result<()> {
        self.c().execute("UPDATE nodes SET config_rev = ?2 WHERE id = ?1", params![id, rev as i64])?;
        Ok(())
    }

    pub fn set_node_settings(&self, id: &str, max_parallel: usize, static_addr: Option<&str>) -> Result<()> {
        self.c().execute(
            "UPDATE nodes SET max_parallel_jobs = ?2, static_addr = ?3, config_rev = config_rev + 1 WHERE id = ?1",
            params![id, max_parallel as i64, static_addr],
        )?;
        Ok(())
    }

    /// Forgets a Node (e.g. after `skytender agent unpair` or decommissioning) with everything
    /// stored about it, including its repo passwords. Its open alerts are closed.
    pub fn delete_node(&self, id: &str) -> Result<()> {
        let c = self.c();
        for t in ["items", "plan_since", "absences", "jobs", "events", "event_logs", "secrets"] {
            c.execute(&format!("DELETE FROM {t} WHERE node_id = ?1"), [id])?;
        }
        c.execute(
            "UPDATE alerts SET cleared_at = ?2 WHERE node_id = ?1 AND cleared_at IS NULL",
            params![id, ts(Utc::now())],
        )?;
        c.execute("DELETE FROM nodes WHERE id = ?1", [id])?;
        Ok(())
    }

    // ------------------------------------------------------------ Targets, Sources, Plans

    pub fn targets(&self) -> Result<Vec<Target>> {
        let c = self.c();
        let mut st = c.prepare("SELECT body FROM targets ORDER BY name")?;
        let rows = st.query_map([], |r| from_json(&r.get::<_, String>(0)?))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn target(&self, name: &str) -> Result<Option<Target>> {
        let body: Option<String> =
            self.c().query_row("SELECT body FROM targets WHERE name = ?1", [name], |r| r.get(0)).optional()?;
        Ok(body.map(|b| serde_json::from_str(&b)).transpose()?)
    }

    pub fn put_target(&self, t: &Target) -> Result<()> {
        self.c().execute(
            "INSERT INTO targets(name, body) VALUES (?1, ?2) ON CONFLICT(name) DO UPDATE SET body = excluded.body",
            params![t.name, serde_json::to_string(t)?],
        )?;
        Ok(())
    }

    pub fn delete_target(&self, name: &str) -> Result<()> {
        self.c().execute("DELETE FROM targets WHERE name = ?1", [name])?;
        Ok(())
    }

    fn items<T: DeserializeOwned>(&self, node: &str, kind: &str) -> Result<Vec<T>> {
        let c = self.c();
        let mut st = c.prepare("SELECT body FROM items WHERE node_id = ?1 AND kind = ?2 ORDER BY name")?;
        let rows = st.query_map(params![node, kind], |r| from_json(&r.get::<_, String>(0)?))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn sources(&self, node: &str) -> Result<Vec<Source>> {
        self.items(node, "source")
    }

    pub fn plans(&self, node: &str) -> Result<Vec<Plan>> {
        self.items(node, "plan")
    }

    pub fn all_plans(&self) -> Result<Vec<(String, Plan)>> {
        let c = self.c();
        let mut st = c.prepare("SELECT node_id, body FROM items WHERE kind = 'plan'")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, from_json(&r.get::<_, String>(1)?)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn put_item<T: Serialize>(&self, node: &str, kind: &str, name: &str, body: &T) -> Result<()> {
        self.c().execute(
            "INSERT INTO items(node_id, kind, name, body) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(node_id, kind, name) DO UPDATE SET body = excluded.body",
            params![node, kind, name, serde_json::to_string(body)?],
        )?;
        Ok(())
    }

    pub fn delete_item(&self, node: &str, kind: &str, name: &str) -> Result<()> {
        self.c()
            .execute("DELETE FROM items WHERE node_id = ?1 AND kind = ?2 AND name = ?3", params![node, kind, name])?;
        Ok(())
    }

    /// Saves a Plan that replaces `old` (`None`: a new one).
    pub fn save_plan(&self, node: &str, old: Option<&Plan>, plan: &Plan) -> Result<()> {
        if let Some(old) = old.filter(|o| o.name != plan.name) {
            self.delete_plan(node, &old.name)?;
        }
        self.put_item(node, "plan", &plan.name, plan)?;
        let same = |o: &Plan| {
            o.name == plan.name && o.schedule == plan.schedule && o.target == plan.target && o.enabled == plan.enabled
        };
        if !old.is_some_and(same) {
            self.c().execute(
                "INSERT INTO plan_since(node_id, plan, since) VALUES (?1, ?2, ?3)
                 ON CONFLICT(node_id, plan) DO UPDATE SET since = excluded.since",
                params![node, plan.name, ts(Utc::now())],
            )?;
        }
        Ok(())
    }

    pub fn delete_plan(&self, node: &str, name: &str) -> Result<()> {
        self.delete_item(node, "plan", name)?;
        self.c().execute("DELETE FROM plan_since WHERE node_id = ?1 AND plan = ?2", [node, name])?;
        Ok(())
    }

    /// Since when a Plan has had its name, schedule and target and has been enabled: before that,
    /// no backup can be missing. `None` for Plans adopted from the agent or last changed in 1.5.0 or earlier.
    pub fn plan_since(&self, node: &str, name: &str) -> Result<Option<DateTime<Utc>>> {
        let since: Option<String> = self
            .c()
            .query_row("SELECT since FROM plan_since WHERE node_id = ?1 AND plan = ?2", [node, name], |r| r.get(0))
            .optional()?;
        Ok(parse_ts(since))
    }

    /// Keeps a target in the Node's configuration although no plan uses it (any more): backups
    /// are still there. Without it the agent could no longer list or restore them, and their repo
    /// password would vanish from the emergency kit.
    pub fn keep_target(&self, node: &str, target: &str) -> Result<()> {
        self.put_item(node, KEPT_TARGET, target, &target)
    }

    pub fn unkeep_target(&self, node: &str, target: &str) -> Result<()> {
        self.delete_item(node, KEPT_TARGET, target)
    }

    pub fn kept_targets(&self, node: &str) -> Result<Vec<String>> {
        self.items(node, KEPT_TARGET)
    }

    /// IDs of the Nodes that keep `target`.
    pub fn target_keepers(&self, target: &str) -> Result<Vec<String>> {
        let c = self.c();
        let mut st = c.prepare("SELECT node_id FROM items WHERE kind = ?1 AND name = ?2 ORDER BY node_id")?;
        let rows = st.query_map([KEPT_TARGET, target], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Is there a run of any plan that left a snapshot on `target`?
    pub fn has_snapshot_runs(&self, node: &str, target: &str) -> Result<bool> {
        Ok(self.c().query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE node_id = ?1 AND json_extract(body, '$.target') = ?2
               AND COALESCE(json_extract(body, '$.kind'), 'backup') = 'backup'
               AND json_extract(body, '$.snapshot_id') IS NOT NULL)",
            [node, target],
            |r| r.get(0),
        )?)
    }

    /// Is there a run of `plan` that left a snapshot on `target`?
    pub fn has_plan_snapshots(&self, node: &str, plan: &str, target: &str) -> Result<bool> {
        Ok(self.c().query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE node_id = ?1 AND plan = ?2 AND json_extract(body, '$.target') = ?3
               AND COALESCE(json_extract(body, '$.kind'), 'backup') = 'backup'
               AND json_extract(body, '$.snapshot_id') IS NOT NULL)",
            [node, plan, target],
            |r| r.get(0),
        )?)
    }

    pub fn has_items(&self, node: &str) -> Result<bool> {
        Ok(self.c().query_row("SELECT EXISTS(SELECT 1 FROM items WHERE node_id = ?1)", [node], |r| r.get(0))?)
    }

    // ------------------------------------------------------------ Events and jobs

    /// From which of the agent's events on to fetch, given the ID of its database and the highest
    /// number in there.
    ///
    /// A reinstalled agent counts events and jobs from 1 again. Stored under these numbers they
    /// would overwrite the Node's earlier runs, so from then on [`Db::insert_events`] adds what
    /// has been reached so far. Agents before 1.6.0 send no ID; there only a lower number shows it.
    pub fn next_events(&self, node: &str, log_id: &str, last_seq: i64) -> Result<i64> {
        let mut c = self.c();
        let tx = c.transaction()?;
        let fetched: i64 = tx.query_row("SELECT event_seq FROM nodes WHERE id = ?1", [node], |r| r.get(0))?;
        let known: String = tx
            .query_row("SELECT log_id FROM event_logs WHERE node_id = ?1", [node], |r| r.get(0))
            .optional()?
            .unwrap_or_default();
        let new = if known.is_empty() || log_id.is_empty() {
            // 0: also a log whose old entries have all been removed
            last_seq < fetched && (last_seq > 0 || !log_id.is_empty())
        } else {
            known != log_id
        };
        if new || known != log_id {
            tx.execute(
                "INSERT INTO event_logs(node_id, log_id, seq_base, job_base) VALUES (?1, ?2, 0, 0)
                 ON CONFLICT(node_id) DO UPDATE SET log_id = excluded.log_id",
                [node, log_id],
            )?;
        }
        if new {
            tx.execute(
                "UPDATE event_logs SET
                   seq_base = MAX(seq_base, (SELECT COALESCE(MAX(seq), 0) FROM events WHERE node_id = ?1)),
                   job_base = MAX(job_base, (SELECT COALESCE(MAX(id), 0) FROM jobs WHERE node_id = ?1))
                 WHERE node_id = ?1",
                [node],
            )?;
            tx.execute("UPDATE nodes SET event_seq = 0 WHERE id = ?1", [node])?;
            tracing::warn!(node, "the agent has a new database – its runs are numbered on from the earlier ones");
        }
        tx.commit()?;
        Ok(if new || last_seq < fetched { 0 } else { fetched })
    }

    /// Stores a Node's events; job results also go into `jobs`.
    pub fn insert_events(&self, node: &str, events: &[Event]) -> Result<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        let (seq_base, job_base): (i64, i64) = tx
            .query_row("SELECT seq_base, job_base FROM event_logs WHERE node_id = ?1", [node], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?
            .unwrap_or_default();
        for e in events {
            let mut e = e.clone();
            e.seq += seq_base;
            match &mut e.kind {
                EventKind::JobStarted { job_id, .. } => *job_id += job_base,
                EventKind::JobFinished { job } => job.id += job_base,
                _ => {}
            }
            let body = serde_json::to_string(&e)?;
            let kind = serde_json::to_value(&e.kind)?.get("kind").and_then(|k| k.as_str()).unwrap_or("").to_string();
            tx.execute(
                "INSERT OR IGNORE INTO events(node_id, seq, ts, kind, body) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![node, e.seq, ts(e.ts), kind, body],
            )?;
            if let EventKind::JobFinished { job } = &e.kind {
                tx.execute(
                    "INSERT INTO jobs(node_id, id, plan, status, started_at, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(node_id, id) DO UPDATE SET status = excluded.status, body = excluded.body",
                    params![
                        node,
                        job.id,
                        job.plan,
                        job.status.as_str(),
                        ts(job.started_at),
                        serde_json::to_string(job)?
                    ],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn recent_jobs(&self, node: &str, limit: usize) -> Result<Vec<JobRecord>> {
        let c = self.c();
        let mut st =
            c.prepare("SELECT body FROM jobs WHERE node_id = ?1 ORDER BY started_at DESC, id DESC LIMIT ?2")?;
        let rows = st.query_map(params![node, limit as i64], |r| from_json(&r.get::<_, String>(0)?))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// All runs of all nodes that started at or after `since`.
    pub fn jobs_since(&self, since: DateTime<Utc>) -> Result<Vec<JobRecord>> {
        let c = self.c();
        let mut st = c.prepare("SELECT body FROM jobs WHERE started_at >= ?1")?;
        let rows = st.query_map(params![ts(since)], |r| from_json(&r.get::<_, String>(0)?))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// One page of a Node's runs that match `f`, newest first.
    pub fn jobs_page(&self, node: &str, f: &RunFilter, limit: usize, offset: usize) -> Result<Vec<JobRecord>> {
        let (cond, mut args) = f.sql(node);
        args.push(Value::Integer(limit as i64));
        args.push(Value::Integer(offset as i64));
        let c = self.c();
        let mut st = c.prepare(&format!(
            "SELECT body FROM jobs WHERE {cond} ORDER BY started_at DESC, id DESC LIMIT ? OFFSET ?"
        ))?;
        let rows = st.query_map(params_from_iter(args), |r| from_json(&r.get::<_, String>(0)?))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Number of a Node's runs that match `f`.
    pub fn job_count(&self, node: &str, f: &RunFilter) -> Result<usize> {
        let (cond, args) = f.sql(node);
        let n: i64 =
            self.c()
                .query_row(&format!("SELECT COUNT(*) FROM jobs WHERE {cond}"), params_from_iter(args), |r| r.get(0))?;
        Ok(n as usize)
    }

    /// The plans, maintenance tasks and restores a Node has runs of: (plan key, job kind,
    /// target), by key. A key can come with several targets: restore keys repeat (`restore:1`
    /// for each target, and again after an agent restart), and a plan may have moved.
    pub fn job_plans(&self, node: &str) -> Result<Vec<(String, String, String)>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT DISTINCT plan, COALESCE(json_extract(body, '$.kind'), 'backup'), COALESCE(json_extract(body, '$.target'), '')
             FROM jobs WHERE node_id = ?1 ORDER BY 1, 2, 3",
        )?;
        let rows = st.query_map([node], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Up to when the backups of a plan on a target have been deleted: (plan, target) → start of
    /// the job that deleted them. After failed attempts the first one counts: backups that a
    /// new plan of the same name made between the attempts are kept.
    pub fn deleted_backups(&self, node: &str) -> Result<HashMap<(String, String), DateTime<Utc>>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT body FROM jobs WHERE node_id = ?1 AND json_extract(body, '$.kind') = 'delete' ORDER BY started_at, id",
        )?;
        let rows = st.query_map([node], |r| from_json::<JobRecord>(&r.get::<_, String>(0)?))?;
        let (mut first, mut done) = (HashMap::new(), HashMap::new());
        for j in rows {
            let j = j?;
            let key = (j.plan.strip_prefix("delete:").unwrap_or(&j.plan).to_string(), j.target.clone());
            let start = *first.entry(key.clone()).or_insert(j.started_at);
            if j.status == JobStatus::Success {
                first.remove(&key);
                done.insert(key, start);
            }
        }
        Ok(done)
    }

    /// The newest deletion of each plan's backups on each target, where the agent has given up.
    pub fn failed_deletions(&self, node: &str) -> Result<Vec<JobRecord>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT body FROM jobs WHERE node_id = ?1 AND json_extract(body, '$.kind') = 'delete' ORDER BY started_at, id",
        )?;
        let rows = st.query_map([node], |r| from_json::<JobRecord>(&r.get::<_, String>(0)?))?;
        let mut newest = BTreeMap::new();
        for j in rows {
            let j = j?;
            newest.insert((j.plan.clone(), j.target.clone()), j);
        }
        Ok(newest.into_values().filter(|j| j.gave_up).collect())
    }

    /// Deletes history older than `before`: all events, and the successful and cancelled runs
    /// except each plan's newest. Runs that failed, warned or were interrupted are kept. Returns the number
    /// of (runs, events) deleted.
    pub fn prune_history(&self, before: DateTime<Utc>) -> Result<(usize, usize)> {
        let mut c = self.c();
        let tx = c.transaction()?;
        let jobs = tx.execute(
            "DELETE FROM jobs WHERE started_at < ?1 AND status IN ('success', 'cancelled')
               AND started_at < (SELECT MAX(j.started_at) FROM jobs j WHERE j.node_id = jobs.node_id AND j.plan = jobs.plan)",
            [ts(before)],
        )?;
        let events = tx.execute("DELETE FROM events WHERE ts < ?1", [ts(before)])?;
        tx.commit()?;
        Ok((jobs, events))
    }

    /// Targets that no longer exist but that Nodes still have runs of. [`Db::prune_history`] never
    /// removes these completely, so their plans and tasks would stay in the run filter for good.
    pub fn former_targets(&self) -> Result<Vec<FormerTarget>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT json_extract(body, '$.target') AS target, json_group_array(DISTINCT node_id), COUNT(*), MAX(started_at)
             FROM jobs WHERE target != '' AND target NOT IN (SELECT name FROM targets) GROUP BY target ORDER BY target",
        )?;
        let rows = st.query_map([], |r| {
            Ok(FormerTarget {
                name: r.get(0)?,
                nodes: from_json(&r.get::<_, String>(1)?)?,
                runs: r.get::<_, i64>(2)? as usize,
                last_run: parse_ts(r.get(3)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Deletes all Nodes' runs on `target` and the events about it. Returns the number of runs.
    pub fn delete_target_history(&self, target: &str) -> Result<usize> {
        let mut c = self.c();
        let tx = c.transaction()?;
        let jobs = tx.execute("DELETE FROM jobs WHERE json_extract(body, '$.target') = ?1", [target])?;
        // `job_finished` has the target in its job, the others have it at the top
        tx.execute(
            "DELETE FROM events WHERE COALESCE(json_extract(body, '$.job.target'), json_extract(body, '$.target')) = ?1",
            [target],
        )?;
        tx.commit()?;
        Ok(jobs)
    }

    #[cfg(test)]
    pub fn recent_events(&self, node: &str, limit: usize) -> Result<Vec<Event>> {
        self.events_page(node, &EventFilter { runs: true, ..EventFilter::default() }, limit)
    }

    /// Up to `limit` of a Node's events, newest first, as narrowed by `f`.
    pub fn events_page(&self, node: &str, f: &EventFilter, limit: usize) -> Result<Vec<Event>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT body FROM events WHERE node_id = ?1
               AND (?2 IS NULL OR seq < ?2) AND (?3 IS NULL OR seq > ?3)
               AND (?4 OR kind NOT IN ('job_started', 'job_finished'))
             ORDER BY seq DESC LIMIT ?5",
        )?;
        let rows = st.query_map(params![node, f.before, f.after, f.runs, limit as i64], |r| {
            from_json(&r.get::<_, String>(0)?)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ------------------------------------------------------------ Alerts

    pub fn open_alerts(&self) -> Result<Vec<Alert>> {
        let c = self.c();
        let mut st = c.prepare("SELECT * FROM alerts WHERE cleared_at IS NULL ORDER BY raised_at DESC")?;
        let rows = st.query_map([], alert_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn recent_alerts(&self, limit: usize) -> Result<Vec<Alert>> {
        let c = self.c();
        let mut st = c.prepare("SELECT * FROM alerts ORDER BY id DESC LIMIT ?1")?;
        let rows = st.query_map([limit as i64], alert_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Opens an alert unless one is already open for `key`. `Some` = new.
    pub fn raise_alert(
        &self,
        key: &str,
        kind: &str,
        node: Option<&str>,
        plan: Option<&str>,
        msg: &str,
    ) -> Result<Option<Alert>> {
        let c = self.c();
        let open: bool =
            c.query_row("SELECT EXISTS(SELECT 1 FROM alerts WHERE key = ?1 AND cleared_at IS NULL)", [key], |r| {
                r.get(0)
            })?;
        if open {
            c.execute("UPDATE alerts SET message = ?2 WHERE key = ?1 AND cleared_at IS NULL", params![key, msg])?;
            return Ok(None);
        }
        c.execute(
            "INSERT INTO alerts(key, kind, node_id, plan, message, raised_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![key, kind, node, plan, msg, ts(Utc::now())],
        )?;
        let id = c.last_insert_rowid();
        Ok(Some(c.query_row("SELECT * FROM alerts WHERE id = ?1", [id], alert_from_row)?))
    }

    /// Closes the open alert for `key`. `Some` = one was open.
    pub fn clear_alert(&self, key: &str) -> Result<Option<Alert>> {
        let c = self.c();
        let open = c
            .query_row("SELECT * FROM alerts WHERE key = ?1 AND cleared_at IS NULL", [key], alert_from_row)
            .optional()?;
        if let Some(mut a) = open {
            let now = Utc::now();
            c.execute("UPDATE alerts SET cleared_at = ?2 WHERE id = ?1", params![a.id, ts(now)])?;
            a.cleared_at = Some(now);
            return Ok(Some(a));
        }
        Ok(None)
    }

    pub fn open_alert_keys(&self) -> Result<Vec<String>> {
        let c = self.c();
        let mut st = c.prepare("SELECT key FROM alerts WHERE cleared_at IS NULL")?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skytender_pki::discovery::Announcement;

    fn found(id: &str, fleet: &str) -> Found {
        Found {
            announcement: Announcement {
                id: id.into(),
                name: "server1".into(),
                version: "0.1.0".into(),
                os: "linux".into(),
                fleet: fleet.into(),
                port: 7443,
            },
            addrs: vec!["192.0.2.10".parse().unwrap()],
        }
    }

    #[test]
    fn discovery_states() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.upsert_discovered(&found("a", UNPAIRED), "f1").unwrap(), NodeState::Pending);
        assert_eq!(db.upsert_discovered(&found("b", "other"), "f1").unwrap(), NodeState::Foreign);
        assert_eq!(db.upsert_discovered(&found("c", "f1"), "f1").unwrap(), NodeState::Paired);
        let c = db.node("c").unwrap().unwrap();
        assert!(c.paired_at.is_some(), "Node with our fleet is adopted directly");
        assert_eq!(c.addrs, vec!["192.0.2.10"]);
        assert_eq!(db.nodes().unwrap().len(), 3);
    }

    #[test]
    fn snapshot_and_restore() {
        let d = tempfile::tempdir().unwrap();
        let a = Db::open(&d.path().join("a.db")).unwrap();
        a.set_epoch(7).unwrap();
        a.upsert_discovered(&found("n", "f1"), "f1").unwrap();
        a.put_secrets("n", "fp1", b"encrypted").unwrap();
        let bytes = a.snapshot_bytes(&d.path().join("tmp.db")).unwrap();
        let b = Db::open(&d.path().join("b.db")).unwrap();
        b.set_epoch(1).unwrap();
        std::fs::write(d.path().join("snap.db"), &bytes).unwrap();
        b.restore_from(&d.path().join("snap.db")).unwrap();
        assert_eq!(b.epoch().unwrap(), 7);
        assert!(b.node("n").unwrap().is_some());
        assert_eq!(b.secrets_fingerprint("n").unwrap().as_deref(), Some("fp1"));
        assert_eq!(b.all_secrets().unwrap()[0].1, b"encrypted");
    }

    #[test]
    fn alerts_open_once_and_clear() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.raise_alert("k", "failed", Some("n"), Some("p"), "broken").unwrap().is_some());
        assert!(db.raise_alert("k", "failed", Some("n"), Some("p"), "still broken").unwrap().is_none());
        assert_eq!(db.open_alerts().unwrap()[0].message, "still broken");
        assert!(db.clear_alert("k").unwrap().is_some());
        assert!(db.clear_alert("k").unwrap().is_none());
        assert!(db.raise_alert("k", "failed", Some("n"), Some("p"), "again").unwrap().is_some());
        assert_eq!(db.recent_alerts(10).unwrap().len(), 2);
    }

    #[test]
    fn items_and_revs() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_discovered(&found("n", "f1"), "f1").unwrap();
        let t: Target = toml_target();
        db.put_target(&t).unwrap();
        assert_eq!(db.target("pcloud").unwrap().unwrap(), t);
        let s: Source = serde_json::from_str(r#"{"name":"etc","paths":["/etc"]}"#).unwrap();
        db.put_item("n", "source", &s.name, &s).unwrap();
        assert!(db.has_items("n").unwrap());
        assert_eq!(db.sources("n").unwrap(), vec![s]);
        let p: Plan =
            serde_json::from_str(r#"{"name":"p","source":"etc","target":"pcloud","schedule":{"every":"1h"}}"#).unwrap();
        db.put_item("n", "plan", &p.name, &p).unwrap();
        db.bump_rev("n").unwrap();
        db.bump_revs_for_target("pcloud").unwrap();
        db.bump_revs_for_target("other").unwrap();
        assert_eq!(db.node("n").unwrap().unwrap().config_rev, 2);
    }

    fn run(id: i64, plan: &str, status: &str, age_days: i64, extra: &str) -> Event {
        let t = Utc::now() - chrono::Duration::days(age_days) - chrono::Duration::minutes(id);
        let job: JobRecord = serde_json::from_str(&format!(
            r#"{{"id":{id},"plan":"{plan}","target":"pcloud","trigger":"schedule","initial":false,
                "started_at":"{}","status":"{status}","retries":0,"file_errors":0{extra}}}"#,
            t.to_rfc3339()
        ))
        .unwrap();
        Event { seq: id, ts: t, kind: EventKind::JobFinished { job } }
    }

    fn ids(db: &Db, f: &RunFilter) -> Vec<i64> {
        db.jobs_page("n", f, 100, 0).unwrap().iter().map(|j| j.id).collect()
    }

    #[test]
    fn run_filters() {
        let db = Db::open_in_memory().unwrap();
        let unchanged = r#","files_new":0,"files_changed":0,"snapshot_id":"abc12345ff""#;
        db.insert_events(
            "n",
            &[
                run(1, "home", "success", 20, r#","files_new":5,"files_changed":0,"snapshot_id":"9f3c2a71aa""#),
                run(2, "home", "success", 0, unchanged),
                run(3, "home", "failed", 0, r#","error":"rclone: 503 Service_Unavailable""#),
                run(4, "docs", "warning", 0, r#","files_new":0,"files_changed":0"#),
                run(5, "prune:pcloud", "success", 0, r#","kind":"prune","files_new":0,"files_changed":0"#),
                run(6, "docs", "success", 0, r#","snapshot_id":"77aa""#), // older agent: no file counts
            ],
        )
        .unwrap();
        db.insert_events("other", &[run(7, "home", "failed", 0, "")]).unwrap();
        let all = RunFilter::default();
        assert_eq!(ids(&db, &all), [2, 3, 4, 5, 6, 1], "newest first, only this node");
        assert_eq!(db.job_count("n", &all).unwrap(), 6);
        let hide = RunFilter { hide_unchanged: true, ..all.clone() };
        assert_eq!(ids(&db, &hide), [3, 4, 5, 6, 1], "only #2 is an unchanged backup");
        let f = RunFilter { statuses: vec!["failed", "warning"], ..all.clone() };
        assert_eq!(ids(&db, &f), [3, 4]);
        assert_eq!(ids(&db, &RunFilter { plan: Some("docs".into()), ..all.clone() }), [4, 6]);
        assert_eq!(ids(&db, &RunFilter { trigger: Some("retry"), ..all.clone() }), Vec::<i64>::new());
        assert_eq!(
            ids(&db, &RunFilter { since: Some(Utc::now() - chrono::Duration::days(7)), ..all.clone() }),
            [2, 3, 4, 5, 6]
        );
        let text = |q: &str| ids(&db, &RunFilter { text: Some(q.into()), ..all.clone() });
        assert_eq!(text("#4"), [4], "run number");
        assert_eq!(text("9F3C"), [1], "start of a snapshot ID");
        assert_eq!(text("3c2a"), Vec::<i64>::new(), "snapshot IDs match from their start only");
        assert_eq!(text("503 service"), [3], "error text, any case");
        assert_eq!(text("%"), Vec::<i64>::new(), "LIKE wildcards are literal");
        assert_eq!(text("service_"), [3]);
        assert_eq!(text("prune"), [5], "plan/task key");
        let plans: Vec<String> =
            db.job_plans("n").unwrap().into_iter().map(|p| format!("{}/{}/{}", p.0, p.1, p.2)).collect();
        assert_eq!(plans, ["docs/backup/pcloud", "home/backup/pcloud", "prune:pcloud/prune/pcloud"]);
    }

    #[test]
    fn manual_runs_are_never_hidden_as_unchanged() {
        let db = Db::open_in_memory().unwrap();
        let unchanged = r#","files_new":0,"files_changed":0"#;
        db.insert_events("n", &[run(1, "home", "success", 0, unchanged), run(2, "home", "success", 0, unchanged)])
            .unwrap();
        db.c().execute("UPDATE jobs SET body = json_set(body, '$.trigger', 'manual') WHERE id = 2", []).unwrap();
        let hide = RunFilter { hide_unchanged: true, ..RunFilter::default() };
        assert_eq!(ids(&db, &hide), [2], "the scheduled run is hidden, the manual one isn't");
        assert_eq!(db.job_count("n", &hide).unwrap(), 1);
    }

    #[test]
    fn deleted_backups_by_plan_and_target() {
        let db = Db::open_in_memory().unwrap();
        let del = r#","kind":"delete""#;
        let evs = [
            run(1, "delete:home", "success", 9, del),
            run(2, "delete:home", "failed", 5, del),
            run(3, "home", "success", 4, ""), // a new plan's backup between the attempts
            run(4, "delete:home", "success", 3, del),
            run(5, "delete:docs", "failed", 2, del),
        ];
        db.insert_events("n", &evs).unwrap();
        let got = db.deleted_backups("n").unwrap();
        let first_attempt = evs[1].ts.timestamp_millis();
        assert_eq!(got.len(), 1, "a failed deletion doesn't count");
        assert_eq!(got[&("home".to_string(), "pcloud".to_string())].timestamp_millis(), first_attempt);
        assert!(db.deleted_backups("other").unwrap().is_empty());
    }

    #[test]
    fn restores_filter_by_target() {
        let db = Db::open_in_memory().unwrap();
        let restore = r#","kind":"restore""#;
        db.insert_events(
            "n",
            &[
                run(1, "restore:1", "success", 0, restore),
                run(2, "restore:1", "success", 0, restore), // the agent counts from 1 again after a restart
                run(3, "restore:2", "success", 0, restore),
                run(4, "home", "success", 0, ""),
            ],
        )
        .unwrap();
        db.c().execute("UPDATE jobs SET body = json_set(body, '$.target', 'kdrive') WHERE id = 3", []).unwrap();
        let by = |t: &str| ids(&db, &RunFilter { plan: Some(restore_filter_key(t)), ..RunFilter::default() });
        assert_eq!(by("pcloud"), [1, 2]);
        assert_eq!(by("kdrive"), [3]);
        db.c().execute("UPDATE jobs SET body = json_set(body, '$.target', 'kdrive') WHERE id = 2", []).unwrap();
        let plans: Vec<String> = db.job_plans("n").unwrap().into_iter().map(|p| format!("{}/{}", p.0, p.2)).collect();
        assert_eq!(
            plans,
            ["home/pcloud", "restore:1/kdrive", "restore:1/pcloud", "restore:2/kdrive"],
            "every target of a shared key"
        );
    }

    #[test]
    fn prune_history_keeps_problems_and_newest() {
        let db = Db::open_in_memory().unwrap();
        db.insert_events(
            "n",
            &[
                run(1, "home", "success", 200, ""),
                run(2, "home", "failed", 200, ""),
                run(3, "home", "success", 1, ""),
                run(4, "docs", "success", 300, ""), // docs' newest run: kept however old
                run(5, "docs", "interrupted", 400, ""),
                run(6, "home", "cancelled", 200, ""),
            ],
        )
        .unwrap();
        let (runs, events) = db.prune_history(Utc::now() - chrono::Duration::days(180)).unwrap();
        assert_eq!((runs, events), (2, 5));
        assert_eq!(ids(&db, &RunFilter::default()), [3, 2, 4, 5]);
        assert_eq!(db.recent_events("n", 10).unwrap().len(), 1);
    }

    #[test]
    fn event_pages() {
        let db = Db::open_in_memory().unwrap();
        let woke = |seq: i64| Event { seq, ts: Utc::now(), kind: EventKind::Woke { slept_secs: 60 } };
        db.insert_events(
            "n",
            &[woke(1), run(2, "home", "success", 0, ""), woke(3), woke(4), run(5, "home", "failed", 0, "")],
        )
        .unwrap();
        let seqs = |f: EventFilter, limit: usize| -> Vec<i64> {
            db.events_page("n", &f, limit).unwrap().iter().map(|e| e.seq).collect()
        };
        assert_eq!(seqs(EventFilter::default(), 10), [4, 3, 1]);
        assert_eq!(seqs(EventFilter { runs: true, ..EventFilter::default() }, 10), [5, 4, 3, 2, 1]);
        assert_eq!(seqs(EventFilter { runs: true, ..EventFilter::default() }, 2), [5, 4]);
        assert_eq!(seqs(EventFilter { before: Some(4), ..EventFilter::default() }, 10), [3, 1]);
        assert_eq!(seqs(EventFilter { after: Some(3), runs: true, ..EventFilter::default() }, 10), [5, 4]);
    }

    fn toml_target() -> Target {
        serde_json::from_str(r#"{"name":"pcloud","remote":"pcloud"}"#).unwrap()
    }
}
