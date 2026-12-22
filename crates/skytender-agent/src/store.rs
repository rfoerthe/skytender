//! Local agent state (SQLite): job history, plan state, event buffer.

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use skytender_proto::api::RestoreRequest;
use skytender_proto::config::Target;
use skytender_proto::event::{Event, EventKind};
use skytender_proto::status::{JobKind, JobRecord, JobStatus, Trigger};

use crate::schedule::PlanState;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS jobs (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    plan              TEXT NOT NULL,
    target            TEXT NOT NULL,
    trigger           TEXT NOT NULL,
    initial           INTEGER NOT NULL,
    started_at        TEXT NOT NULL,
    finished_at       TEXT,
    status            TEXT NOT NULL,
    exit_code         INTEGER,
    snapshot_id       TEXT,
    files_new         INTEGER,
    files_changed     INTEGER,
    data_added        INTEGER,
    data_added_packed INTEGER,
    bytes_processed   INTEGER,
    duration_secs     REAL,
    retries           INTEGER NOT NULL DEFAULT 0,
    file_errors       INTEGER NOT NULL DEFAULT 0,
    error             TEXT
);
CREATE INDEX IF NOT EXISTS jobs_plan ON jobs(plan, id);
CREATE TABLE IF NOT EXISTS plan_state (
    plan                 TEXT PRIMARY KEY,
    last_slot            TEXT,
    last_attempt         TEXT,
    last_finished        TEXT,
    last_success         TEXT,
    last_status          TEXT,
    last_trigger         TEXT,
    slot_failures        INTEGER NOT NULL DEFAULT 0,
    consecutive_failures INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS events (
    seq  INTEGER PRIMARY KEY AUTOINCREMENT,
    ts   TEXT NOT NULL,
    body TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
INSERT OR IGNORE INTO meta(key, value) VALUES ('event_log_id', lower(hex(randomblob(16))));
CREATE TABLE IF NOT EXISTS restores (
    id   INTEGER PRIMARY KEY AUTOINCREMENT,
    body TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS deletions (
    id   INTEGER PRIMARY KEY AUTOINCREMENT,
    body TEXT NOT NULL
);
"#;

/// Columns added after phase 1.
fn migrate(c: &Connection) -> Result<()> {
    let cols: Vec<String> = c
        .prepare("SELECT name FROM pragma_table_info('jobs')")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if !cols.iter().any(|c| c == "kind") {
        c.execute_batch("ALTER TABLE jobs ADD COLUMN kind TEXT NOT NULL DEFAULT 'backup'")?;
    }
    if !cols.iter().any(|c| c == "detail") {
        c.execute_batch("ALTER TABLE jobs ADD COLUMN detail TEXT")?;
    }
    Ok(())
}

/// Request to delete all backups of a plan. Kept in the database until it is done, because
/// the server drops the plan (and maybe the target) from the configuration right away: the
/// request has everything it needs and survives a restart of the agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Deletion {
    pub plan: String,
    pub target: Target,
    /// Only snapshots up to this time are deleted: a new plan of the same name keeps its own.
    pub requested_at: DateTime<Utc>,
    /// Earliest start (retry after a failure).
    pub not_before: DateTime<Utc>,
    pub failures: u32,
}

/// A restore that hasn't started yet. Kept here so that a restart of the agent doesn't lose it,
/// and with its target, which may leave the configuration in the meantime.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueuedRestore {
    pub request: RestoreRequest,
    pub target: Target,
    pub requested_at: DateTime<Utc>,
}

pub struct Store {
    conn: Mutex<Connection>,
}

fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn parse_ts(s: Option<String>) -> Option<DateTime<Utc>> {
    s.and_then(|s| DateTime::parse_from_rfc3339(&s).ok()).map(|t| t.with_timezone(&Utc))
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening database {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA).context("creating schema")?;
        migrate(&conn)?;
        Ok(Store { conn: Mutex::new(conn) })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Store { conn: Mutex::new(conn) })
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn plan_state(&self, plan: &str) -> Result<PlanState> {
        let c = self.conn();
        let st = c
            .query_row(
                "SELECT last_slot, last_attempt, last_finished, last_success, last_status, last_trigger,
                        slot_failures, consecutive_failures FROM plan_state WHERE plan = ?1",
                [plan],
                |r| {
                    Ok(PlanState {
                        last_slot: parse_ts(r.get(0)?),
                        last_attempt: parse_ts(r.get(1)?),
                        last_finished: parse_ts(r.get(2)?),
                        last_success: parse_ts(r.get(3)?),
                        last_status: r.get::<_, Option<String>>(4)?.and_then(|s| s.parse().ok()),
                        last_trigger: r.get::<_, Option<String>>(5)?.and_then(|s| s.parse().ok()),
                        slot_failures: r.get(6)?,
                        consecutive_failures: r.get(7)?,
                    })
                },
            )
            .optional()?;
        Ok(st.unwrap_or_default())
    }

    fn ensure_plan(c: &Connection, plan: &str) -> rusqlite::Result<()> {
        c.execute("INSERT OR IGNORE INTO plan_state(plan) VALUES (?1)", [plan]).map(|_| ())
    }

    pub fn set_last_slot(&self, plan: &str, slot: DateTime<Utc>) -> Result<()> {
        let c = self.conn();
        Self::ensure_plan(&c, plan)?;
        c.execute("UPDATE plan_state SET last_slot = ?2 WHERE plan = ?1", params![plan, ts(slot)])?;
        Ok(())
    }

    /// Creates a running job and updates the plan state.
    /// `slot`: newly served cron slot (resets the retry counter).
    #[allow(clippy::too_many_arguments)]
    pub fn job_started(
        &self,
        kind: JobKind,
        plan: &str,
        target: &str,
        trigger: Trigger,
        initial: bool,
        started_at: DateTime<Utc>,
        slot: Option<DateTime<Utc>>,
    ) -> Result<i64> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO jobs(kind, plan, target, trigger, initial, started_at, status) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'running')",
            params![kind.as_str(), plan, target, trigger.as_str(), initial, ts(started_at)],
        )?;
        let id = tx.last_insert_rowid();
        if matches!(kind, JobKind::Restore | JobKind::Delete) {
            tx.commit()?;
            return Ok(id);
        }
        Self::ensure_plan(&tx, plan)?;
        tx.execute(
            "UPDATE plan_state SET last_attempt = ?2, last_status = 'running', last_trigger = ?3 WHERE plan = ?1",
            params![plan, ts(started_at), trigger.as_str()],
        )?;
        if let Some(slot) = slot {
            tx.execute(
                "UPDATE plan_state SET last_slot = ?2, slot_failures = 0 WHERE plan = ?1",
                params![plan, ts(slot)],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    /// Writes a job's result and updates the plan state.
    pub fn job_finished(&self, j: &JobRecord) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE jobs SET finished_at = ?2, status = ?3, exit_code = ?4, snapshot_id = ?5, files_new = ?6,
                    files_changed = ?7, data_added = ?8, data_added_packed = ?9, bytes_processed = ?10,
                    duration_secs = ?11, retries = ?12, file_errors = ?13, error = ?14, detail = ?15
             WHERE id = ?1",
            params![
                j.id,
                j.finished_at.map(ts),
                j.status.as_str(),
                j.exit_code,
                j.snapshot_id,
                j.files_new.map(|v| v as i64),
                j.files_changed.map(|v| v as i64),
                j.data_added.map(|v| v as i64),
                j.data_added_packed.map(|v| v as i64),
                j.bytes_processed.map(|v| v as i64),
                j.duration_secs,
                j.retries,
                j.file_errors,
                j.error,
                j.detail,
            ],
        )?;
        if matches!(j.kind, JobKind::Restore | JobKind::Delete) {
            tx.commit()?;
            return Ok(());
        }
        Self::ensure_plan(&tx, &j.plan)?;
        let fin = j.finished_at.map(ts);
        tx.execute(
            "UPDATE plan_state SET last_finished = ?2, last_status = ?3 WHERE plan = ?1",
            params![j.plan, fin, j.status.as_str()],
        )?;
        match j.status {
            s if s.is_ok() => {
                tx.execute(
                    "UPDATE plan_state SET last_success = ?2, slot_failures = 0, consecutive_failures = 0 WHERE plan = ?1",
                    params![j.plan, ts(j.started_at)],
                )?;
            }
            JobStatus::Failed => {
                let slot_inc = i32::from(j.trigger != Trigger::Manual);
                tx.execute(
                    "UPDATE plan_state SET slot_failures = slot_failures + ?2,
                            consecutive_failures = consecutive_failures + 1 WHERE plan = ?1",
                    params![j.plan, slot_inc],
                )?;
            }
            _ => {}
        }
        tx.commit()?;
        Ok(())
    }

    /// After a crash/restart: set jobs marked "running" to "interrupted".
    pub fn recover_running(&self, now: DateTime<Utc>) -> Result<Vec<JobRecord>> {
        let running: Vec<JobRecord> = {
            let c = self.conn();
            let mut stmt = c.prepare(&format!("{JOB_SELECT} WHERE status = 'running' ORDER BY id"))?;
            stmt.query_map([], job_from_row)?.collect::<rusqlite::Result<_>>()?
        };
        let mut out = Vec::new();
        for mut j in running {
            j.status = JobStatus::Interrupted;
            j.finished_at = Some(now);
            j.error = Some("Agent was stopped during the run".into());
            self.job_finished(&j)?;
            out.push(j);
        }
        Ok(out)
    }

    pub fn job(&self, id: i64) -> Result<Option<JobRecord>> {
        let c = self.conn();
        Ok(c.query_row(&format!("{JOB_SELECT} WHERE id = ?1"), [id], job_from_row).optional()?)
    }

    pub fn recent_jobs(&self, limit: usize, plan: Option<&str>) -> Result<Vec<JobRecord>> {
        let c = self.conn();
        let mut stmt = c.prepare(&format!("{JOB_SELECT} WHERE (?1 IS NULL OR plan = ?1) ORDER BY id DESC LIMIT ?2"))?;
        let rows = stmt.query_map(params![plan, limit as i64], job_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// After a plan's backups have been deleted: drops what is remembered about its runs up to
    /// `until`. A new plan of the same name would otherwise count as backed up already and an
    /// `every` schedule would wait for the old success to expire. Later runs are kept, and so is
    /// the cron slot.
    pub fn reset_plan_state(&self, plan: &str, until: DateTime<Utc>) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE plan_state SET last_attempt = NULL, last_finished = NULL, last_status = NULL, last_trigger = NULL,
                    slot_failures = 0, consecutive_failures = 0 WHERE plan = ?1 AND last_attempt <= ?2",
            params![plan, ts(until)],
        )?;
        tx.execute(
            "UPDATE plan_state SET last_success = NULL WHERE plan = ?1 AND last_success <= ?2",
            params![plan, ts(until)],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn add_deletion(&self, d: &Deletion) -> Result<i64> {
        let c = self.conn();
        c.execute("INSERT INTO deletions(body) VALUES (?1)", [serde_json::to_string(d)?])?;
        Ok(c.last_insert_rowid())
    }

    pub fn update_deletion(&self, id: i64, d: &Deletion) -> Result<()> {
        self.conn().execute("UPDATE deletions SET body = ?2 WHERE id = ?1", params![id, serde_json::to_string(d)?])?;
        Ok(())
    }

    pub fn remove_deletion(&self, id: i64) -> Result<()> {
        self.conn().execute("DELETE FROM deletions WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn add_restore(&self, r: &QueuedRestore) -> Result<i64> {
        let c = self.conn();
        c.execute("INSERT INTO restores(body) VALUES (?1)", [serde_json::to_string(r)?])?;
        Ok(c.last_insert_rowid())
    }

    pub fn remove_restore(&self, id: i64) -> Result<()> {
        self.conn().execute("DELETE FROM restores WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Restores that haven't started yet, oldest first.
    pub fn restores(&self) -> Result<Vec<(i64, QueuedRestore)>> {
        let c = self.conn();
        let mut stmt = c.prepare("SELECT id, body FROM restores ORDER BY id")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (id, body) = row?;
            Ok((id, serde_json::from_str(&body).with_context(|| format!("restore {id} is corrupt"))?))
        })
        .collect()
    }

    /// Deletions that aren't done yet, oldest first.
    pub fn deletions(&self) -> Result<Vec<(i64, Deletion)>> {
        let c = self.conn();
        let mut stmt = c.prepare("SELECT id, body FROM deletions ORDER BY id")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (id, body) = row?;
            Ok((id, serde_json::from_str(&body).with_context(|| format!("deletion {id} is corrupt"))?))
        })
        .collect()
    }

    pub fn push_event(&self, kind: EventKind) -> Result<Event> {
        let now = Utc::now();
        let body = serde_json::to_string(&kind)?;
        let c = self.conn();
        c.execute("INSERT INTO events(ts, body) VALUES (?1, ?2)", params![ts(now), body])?;
        Ok(Event { seq: c.last_insert_rowid(), ts: now, kind })
    }

    pub fn events_since(&self, since: i64, limit: usize) -> Result<Vec<Event>> {
        let c = self.conn();
        let mut stmt = c.prepare("SELECT seq, ts, body FROM events WHERE seq > ?1 ORDER BY seq LIMIT ?2")?;
        let rows = stmt.query_map(params![since, limit as i64], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, t, body) = row?;
            let kind: EventKind = serde_json::from_str(&body).with_context(|| format!("event {seq} is corrupt"))?;
            out.push(Event { seq, ts: parse_ts(Some(t)).unwrap_or_default(), kind });
        }
        Ok(out)
    }

    /// Random ID of this database, see `NodeStatus::event_log_id`.
    pub fn event_log_id(&self) -> Result<String> {
        Ok(self.conn().query_row("SELECT value FROM meta WHERE key = 'event_log_id'", [], |r| r.get(0))?)
    }

    pub fn max_event_seq(&self) -> Result<i64> {
        Ok(self.conn().query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))?)
    }

    /// Keeps the event buffer small: deletes entries older than `keep_days` or beyond `keep_max`.
    pub fn prune_events(&self, keep_days: i64, keep_max: i64) -> Result<usize> {
        let cutoff = ts(Utc::now() - chrono::TimeDelta::days(keep_days));
        let c = self.conn();
        let a = c.execute("DELETE FROM events WHERE ts < ?1", [cutoff])?;
        let b = c.execute("DELETE FROM events WHERE seq <= (SELECT MAX(seq) FROM events) - ?1", [keep_max])?;
        Ok(a + b)
    }
}

const JOB_SELECT: &str = "SELECT id, plan, target, trigger, initial, started_at, finished_at, status, exit_code,
    snapshot_id, files_new, files_changed, data_added, data_added_packed, bytes_processed, duration_secs,
    retries, file_errors, error, kind, detail FROM jobs";

fn job_from_row(r: &Row<'_>) -> rusqlite::Result<JobRecord> {
    let u = |i: usize| -> rusqlite::Result<Option<u64>> { Ok(r.get::<_, Option<i64>>(i)?.map(|v| v as u64)) };
    Ok(JobRecord {
        id: r.get(0)?,
        plan: r.get(1)?,
        target: r.get(2)?,
        trigger: r.get::<_, String>(3)?.parse().unwrap_or(Trigger::Schedule),
        initial: r.get(4)?,
        started_at: parse_ts(r.get(5)?).unwrap_or_default(),
        finished_at: parse_ts(r.get(6)?),
        status: r.get::<_, String>(7)?.parse().unwrap_or(JobStatus::Failed),
        exit_code: r.get(8)?,
        snapshot_id: r.get(9)?,
        files_new: u(10)?,
        files_changed: u(11)?,
        data_added: u(12)?,
        data_added_packed: u(13)?,
        bytes_processed: u(14)?,
        duration_secs: r.get(15)?,
        retries: r.get(16)?,
        file_errors: r.get(17)?,
        error: r.get(18)?,
        kind: r.get::<_, String>(19)?.parse().unwrap_or_default(),
        detail: r.get(20)?,
        gave_up: false, // only told to the server, in the event
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finish(s: &Store, id: i64, status: JobStatus, trigger: Trigger) -> JobRecord {
        let mut j = s.job(id).unwrap().unwrap();
        j.status = status;
        j.trigger = trigger;
        j.finished_at = Some(j.started_at + chrono::TimeDelta::minutes(5));
        j.data_added_packed = Some(1_000_000);
        j.duration_secs = Some(8.0);
        s.job_finished(&j).unwrap();
        j
    }

    #[test]
    fn job_lifecycle_updates_plan_state() {
        let s = Store::open_in_memory().unwrap();
        let t0 = Utc::now();
        let slot = t0 - chrono::TimeDelta::seconds(5);
        let id = s.job_started(JobKind::Backup, "p", "pcloud", Trigger::Schedule, true, t0, Some(slot)).unwrap();
        let st = s.plan_state("p").unwrap();
        assert_eq!(st.last_status, Some(JobStatus::Running));
        assert_eq!(st.last_slot.map(|t| t.timestamp_millis()), Some(slot.timestamp_millis()));

        finish(&s, id, JobStatus::Failed, Trigger::Schedule);
        let st = s.plan_state("p").unwrap();
        assert_eq!((st.slot_failures, st.consecutive_failures), (1, 1));

        let id2 = s.job_started(JobKind::Backup, "p", "pcloud", Trigger::Manual, true, t0, None).unwrap();
        finish(&s, id2, JobStatus::Failed, Trigger::Manual);
        let st = s.plan_state("p").unwrap();
        assert_eq!((st.slot_failures, st.consecutive_failures), (1, 2), "manual runs don't count toward retries");

        let id3 = s.job_started(JobKind::Backup, "p", "pcloud", Trigger::Retry, true, t0, None).unwrap();
        let j = finish(&s, id3, JobStatus::Success, Trigger::Retry);
        let st = s.plan_state("p").unwrap();
        assert_eq!((st.slot_failures, st.consecutive_failures), (0, 0));
        assert!(st.last_success.is_some());
        assert_eq!(j.upload_mbit_s(), Some(1.0));
        assert_eq!(s.recent_jobs(10, Some("p")).unwrap().len(), 3);
        assert_eq!(s.recent_jobs(10, Some("other")).unwrap().len(), 0);
    }

    #[test]
    fn deleted_backups_reset_the_plan_state() {
        let s = Store::open_in_memory().unwrap();
        let (t0, hour) = (Utc::now(), chrono::TimeDelta::hours(1));
        for plan in ["gone", "other"] {
            let id = s.job_started(JobKind::Backup, plan, "t", Trigger::Schedule, true, t0, Some(t0)).unwrap();
            finish(&s, id, JobStatus::Success, Trigger::Schedule);
        }
        s.reset_plan_state("gone", t0 + hour).unwrap();
        let slot = s.plan_state("gone").unwrap().last_slot;
        assert!(slot.is_some(), "the cron slot stays served");
        assert_eq!(
            s.plan_state("gone").unwrap(),
            PlanState { last_slot: slot, ..Default::default() },
            "like a new plan"
        );
        assert!(s.plan_state("other").unwrap().last_success.is_some());

        // a run of the new plan since the request counts; the old success before it doesn't
        let id = s.job_started(JobKind::Backup, "other", "t", Trigger::Manual, true, t0 + hour * 2, None).unwrap();
        finish(&s, id, JobStatus::Failed, Trigger::Manual);
        s.reset_plan_state("other", t0 + hour).unwrap();
        let st = s.plan_state("other").unwrap();
        assert_eq!((st.last_success, st.last_status), (None, Some(JobStatus::Failed)));
    }

    #[test]
    fn recover_marks_running_interrupted() {
        let s = Store::open_in_memory().unwrap();
        s.job_started(JobKind::Backup, "p", "t", Trigger::Schedule, false, Utc::now(), None).unwrap();
        let rec = s.recover_running(Utc::now()).unwrap();
        assert_eq!(rec.len(), 1);
        assert_eq!(s.plan_state("p").unwrap().last_status, Some(JobStatus::Interrupted));
        assert!(s.recover_running(Utc::now()).unwrap().is_empty());
    }

    #[test]
    fn event_buffer() {
        let s = Store::open_in_memory().unwrap();
        for i in 0..5 {
            s.push_event(EventKind::Woke { slept_secs: i }).unwrap();
        }
        let all = s.events_since(0, 100).unwrap();
        assert_eq!(all.len(), 5);
        let tail = s.events_since(all[2].seq, 100).unwrap();
        assert_eq!(tail.len(), 2);
        assert_eq!(s.prune_events(30, 2).unwrap(), 3);
        assert_eq!(s.events_since(0, 100).unwrap().len(), 2);
    }
    #[test]
    fn restores_and_log_id_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let s = Store::open(&path).unwrap();
        let log = s.event_log_id().unwrap();
        assert_eq!(log.len(), 32);
        let r = QueuedRestore {
            request: RestoreRequest {
                target: "t".into(),
                snapshot: "abcdef12".into(),
                include: vec!["/x".into()],
                destination: Some("/r".into()),
                overwrite: "never".into(),
            },
            target: toml::from_str("name = \"t\"\nremote = \"r\"").unwrap(),
            requested_at: Utc::now(),
        };
        let id = s.add_restore(&r).unwrap();
        drop(s);
        let s = Store::open(&path).unwrap();
        assert_eq!(s.restores().unwrap(), [(id, r)]);
        s.remove_restore(id).unwrap();
        assert!(s.restores().unwrap().is_empty());
        assert_eq!(s.event_log_id().unwrap(), log);
        assert_ne!(Store::open_in_memory().unwrap().event_log_id().unwrap(), log, "a new database has its own");
    }

    #[test]
    fn deletions_survive_a_restart() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("agent.db");
        let s = Store::open(&db).unwrap();
        let now = Utc::now();
        let mut del = Deletion {
            plan: "home".into(),
            target: toml::from_str("name = \"t\"\nremote = \"r\"").unwrap(),
            requested_at: now,
            not_before: now,
            failures: 0,
        };
        let id = s.add_deletion(&del).unwrap();
        del.failures = 1;
        s.update_deletion(id, &del).unwrap();
        drop(s);
        let s = Store::open(&db).unwrap();
        assert_eq!(s.deletions().unwrap(), [(id, del)]);
        s.remove_deletion(id).unwrap();
        assert!(s.deletions().unwrap().is_empty());
    }
}
