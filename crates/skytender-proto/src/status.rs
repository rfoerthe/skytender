//! Status and job structs (local CLI, later the agent API `/v1/status`).

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Running,
    /// Snapshot complete.
    Success,
    /// Snapshot created, but some files couldn't be read (restic exit 3).
    Warning,
    Failed,
    /// Interrupted (agent stopped, sleep …). For initial backups: "will resume".
    Interrupted,
    /// Cancelled on request (server UI or `skytender agent cancel`). A cancelled backup has
    /// already removed the data it uploaded. Not retried and not counted as a failure.
    Cancelled,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Running => "running",
            JobStatus::Success => "success",
            JobStatus::Warning => "warning",
            JobStatus::Failed => "failed",
            JobStatus::Interrupted => "interrupted",
            JobStatus::Cancelled => "cancelled",
        }
    }
    /// Success as far as the schedule is concerned (there's a new snapshot).
    pub fn is_ok(self) -> bool {
        matches!(self, JobStatus::Success | JobStatus::Warning)
    }
}

impl fmt::Display for JobStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for JobStatus {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "running" => JobStatus::Running,
            "success" => JobStatus::Success,
            "warning" => JobStatus::Warning,
            "failed" => JobStatus::Failed,
            "interrupted" => JobStatus::Interrupted,
            "cancelled" => JobStatus::Cancelled,
            _ => return Err(format!("unknown job status '{s}'")),
        })
    }
}

/// Kind of job.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    #[default]
    Backup,
    /// `forget` per plan (retention), followed by `prune`.
    Prune,
    /// `check` (structure).
    Check,
    /// `check --read-data-subset` (data sample).
    Verify,
    Restore,
    /// Removes all backups of one plan: `forget` its snapshots, then `prune`.
    Delete,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::Backup => "backup",
            JobKind::Prune => "prune",
            JobKind::Check => "check",
            JobKind::Verify => "verify",
            JobKind::Restore => "restore",
            JobKind::Delete => "delete",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            JobKind::Backup => "Backup",
            JobKind::Prune => "Prune",
            JobKind::Check => "Check",
            JobKind::Verify => "Data check",
            JobKind::Restore => "Restore",
            JobKind::Delete => "Delete backups",
        }
    }
    pub fn is_maintenance(self) -> bool {
        matches!(self, JobKind::Prune | JobKind::Check | JobKind::Verify)
    }
    /// Key of a maintenance task, e.g. `prune:pcloud`.
    pub fn task_key(self, target: &str) -> String {
        format!("{}:{target}", self.as_str())
    }
}

impl fmt::Display for JobKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for JobKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "backup" => JobKind::Backup,
            "prune" => JobKind::Prune,
            "check" => JobKind::Check,
            "verify" => JobKind::Verify,
            "restore" => JobKind::Restore,
            "delete" => JobKind::Delete,
            _ => return Err(format!("unknown job kind '{s}'")),
        })
    }
}

/// Why a job was started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    Schedule,
    /// A missed cron run is being caught up.
    CatchUp,
    Retry,
    Manual,
}

impl Trigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Trigger::Schedule => "schedule",
            Trigger::CatchUp => "catch_up",
            Trigger::Retry => "retry",
            Trigger::Manual => "manual",
        }
    }
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Trigger {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "schedule" => Trigger::Schedule,
            "catch_up" => Trigger::CatchUp,
            "retry" => Trigger::Retry,
            "manual" => Trigger::Manual,
            _ => return Err(format!("unknown trigger '{s}'")),
        })
    }
}

/// A backup run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobRecord {
    pub id: i64,
    #[serde(default)]
    pub kind: JobKind,
    /// Plan name (backup) or task key (`prune:<target>`, `restore:<n>`, `delete:<plan>`).
    pub plan: String,
    pub target: String,
    pub trigger: Trigger,
    /// Initial backup (this plan has never had a successful run).
    pub initial: bool,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub status: JobStatus,
    pub exit_code: Option<i32>,
    pub snapshot_id: Option<String>,
    pub files_new: Option<u64>,
    pub files_changed: Option<u64>,
    pub data_added: Option<u64>,
    /// Bytes actually uploaded (compressed).
    pub data_added_packed: Option<u64>,
    pub bytes_processed: Option<u64>,
    pub duration_secs: Option<f64>,
    /// Retries reported by restic/rclone (e.g. kDrive 5xx).
    pub retries: u32,
    /// Unreadable files.
    pub file_errors: u32,
    pub error: Option<String>,
    /// Short summary of the result (maintenance/restore), e.g. "12 snapshots removed".
    #[serde(default)]
    pub detail: Option<String>,
    /// Deleting backups: failed, and the agent won't try again on its own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gave_up: bool,
}

/// A requested restore that can't start yet: maintenance has its repo to itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WaitingRestore {
    pub target: String,
    pub snapshot: String,
    pub destination: String,
    pub requested_at: DateTime<Utc>,
}

impl JobRecord {
    /// Upload throughput in Mbit/s (uploaded bytes / duration).
    pub fn upload_mbit_s(&self) -> Option<f64> {
        let bytes = self.data_added_packed.or(self.data_added)?;
        let secs = self.duration_secs?;
        (secs > 0.0).then(|| bytes as f64 * 8.0 / secs / 1e6)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub percent_done: f64,
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub files_done: u64,
    pub total_files: u64,
    pub seconds_elapsed: u64,
    pub seconds_remaining: Option<u64>,
    pub current_files: Vec<String>,
    /// Backup only: data sent to the target so far (`bytes_done` counts what was read).
    #[serde(default)]
    pub transfer: Option<Transfer>,
    /// Prune and delete: what is being done right now. `percent_done`, `files_done` and
    /// `total_files` then count within this step; `total_files` is 0 while there's no count.
    #[serde(default)]
    pub step: Option<String>,
}

/// Transfer speed of a running job, as measured by rclone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Transfer {
    /// Bytes transferred since the run started.
    pub bytes: u64,
    /// Mbit/s over the last few seconds.
    pub current_mbit_s: f64,
    /// Mbit/s since the run started.
    pub average_mbit_s: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunningJob {
    pub job_id: i64,
    #[serde(default)]
    pub kind: JobKind,
    pub plan: String,
    pub target: String,
    pub trigger: Trigger,
    pub initial: bool,
    pub started_at: DateTime<Utc>,
    pub progress: Option<Progress>,
    /// Cancellation was requested: restic is stopping, or (backup) the uploaded data is being removed.
    #[serde(default)]
    pub cancelling: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlanStatus {
    #[serde(default)]
    pub kind: JobKind,
    pub name: String,
    pub source: String,
    pub target: String,
    pub enabled: bool,
    pub schedule: String,
    pub last_success: Option<DateTime<Utc>>,
    pub last_attempt: Option<DateTime<Utc>>,
    pub last_status: Option<JobStatus>,
    pub consecutive_failures: u32,
    /// Next scheduled time (ignoring conditions).
    pub next_due: Option<DateTime<Utc>>,
    /// Why a due plan isn't starting right now (battery, wake delay …).
    pub blocked_by: Option<String>,
    pub queued: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PowerInfo {
    pub on_ac: bool,
    pub battery_percent: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentStatus {
    pub node_id: String,
    pub node_name: String,
    pub version: String,
    pub restic_version: Option<String>,
    pub rclone_version: Option<String>,
    pub rev: u64,
    pub epoch: u64,
    pub started_at: DateTime<Utc>,
    pub awake_since: DateTime<Utc>,
    pub power: Option<PowerInfo>,
    pub running: Vec<RunningJob>,
    pub plans: Vec<PlanStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_restores: Vec<WaitingRestore>,
}
