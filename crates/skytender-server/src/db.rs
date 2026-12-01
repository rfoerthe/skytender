//! Server database (SQLite).
//!
//! Targets, Sources and Plans are stored as JSON of the proto types, exactly in the
//! form in which they are sent to the agents.

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use skytender_pki::discovery::{Found, UNPAIRED};
use skytender_proto::api::NodeStatus;
use skytender_proto::config::{Plan, Source, Target};
use skytender_proto::event::{Event, EventKind};
use skytender_proto::status::JobRecord;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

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

pub struct Db {
    conn: Mutex<Connection>,
}

fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn parse_ts(s: Option<String>) -> Option<DateTime<Utc>> {
    s.and_then(|s| DateTime::parse_from_rfc3339(&s).ok()).map(|t| t.with_timezone(&Utc))
}

fn from_json<T: DeserializeOwned>(s: &str) -> rusqlite::Result<T> {
    serde_json::from_str(s).map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e)))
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
            params![a.id, a.name, a.os, a.version, state.as_str(), a.fleet, serde_json::to_string(&addrs)?, a.port, now],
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
        self.c().execute(
            "UPDATE nodes SET last_contact = ?2, last_error = NULL, status = ?3, name = ?4, version = ?5,
                 applied_rev = ?6, applied_epoch = ?7, managed = ?8
             WHERE id = ?1",
            params![
                id,
                ts(Utc::now()),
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
        self.c().execute("UPDATE nodes SET config_rev = config_rev + 1 WHERE state = 'paired' AND config_rev > 0", [])?;
        Ok(())
    }

    /// Bumps the revision of all Nodes whose Plans use the Target.
    pub fn bump_revs_for_target(&self, target: &str) -> Result<()> {
        let nodes: Vec<String> =
            self.all_plans()?.into_iter().filter(|(_, p)| p.target == target).map(|(n, _)| n).collect();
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

    /// Forgets a Node (e.g. after `skytender agent unpair` or decommissioning).
    pub fn delete_node(&self, id: &str) -> Result<()> {
        let c = self.c();
        for t in ["items", "jobs", "events", "secrets"] {
            c.execute(&format!("DELETE FROM {t} WHERE node_id = ?1"), [id])?;
        }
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
        self.c().execute("DELETE FROM items WHERE node_id = ?1 AND kind = ?2 AND name = ?3", params![node, kind, name])?;
        Ok(())
    }

    pub fn has_items(&self, node: &str) -> Result<bool> {
        Ok(self.c().query_row("SELECT EXISTS(SELECT 1 FROM items WHERE node_id = ?1)", [node], |r| r.get(0))?)
    }

    // ------------------------------------------------------------ Events and jobs

    /// Stores a Node's events; job results also go into `jobs`.
    pub fn insert_events(&self, node: &str, events: &[Event]) -> Result<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        for e in events {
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
                    params![node, job.id, job.plan, job.status.as_str(), ts(job.started_at), serde_json::to_string(job)?],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn recent_jobs(&self, node: &str, limit: usize) -> Result<Vec<JobRecord>> {
        let c = self.c();
        let mut st = c.prepare("SELECT body FROM jobs WHERE node_id = ?1 ORDER BY started_at DESC, id DESC LIMIT ?2")?;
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

    /// One page of a Node's runs, newest first.
    pub fn jobs_page(&self, node: &str, limit: usize, offset: usize) -> Result<Vec<JobRecord>> {
        let c = self.c();
        let mut st =
            c.prepare("SELECT body FROM jobs WHERE node_id = ?1 ORDER BY started_at DESC, id DESC LIMIT ?2 OFFSET ?3")?;
        let rows = st.query_map(params![node, limit as i64, offset as i64], |r| from_json(&r.get::<_, String>(0)?))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn job_count(&self, node: &str) -> Result<usize> {
        let n: i64 = self.c().query_row("SELECT COUNT(*) FROM jobs WHERE node_id = ?1", params![node], |r| r.get(0))?;
        Ok(n as usize)
    }

    pub fn recent_events(&self, node: &str, limit: usize) -> Result<Vec<Event>> {
        let c = self.c();
        let mut st = c.prepare("SELECT body FROM events WHERE node_id = ?1 ORDER BY seq DESC LIMIT ?2")?;
        let rows = st.query_map(params![node, limit as i64], |r| from_json(&r.get::<_, String>(0)?))?;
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
    pub fn raise_alert(&self, key: &str, kind: &str, node: Option<&str>, plan: Option<&str>, msg: &str) -> Result<Option<Alert>> {
        let c = self.c();
        let open: bool =
            c.query_row("SELECT EXISTS(SELECT 1 FROM alerts WHERE key = ?1 AND cleared_at IS NULL)", [key], |r| r.get(0))?;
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
        let p: Plan = serde_json::from_str(r#"{"name":"p","source":"etc","target":"pcloud","schedule":{"every":"1h"}}"#).unwrap();
        db.put_item("n", "plan", &p.name, &p).unwrap();
        db.bump_rev("n").unwrap();
        db.bump_revs_for_target("pcloud").unwrap();
        db.bump_revs_for_target("other").unwrap();
        assert_eq!(db.node("n").unwrap().unwrap().config_rev, 2);
    }

    fn toml_target() -> Target {
        serde_json::from_str(r#"{"name":"pcloud","remote":"pcloud"}"#).unwrap()
    }
}
