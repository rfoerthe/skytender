//! Events the agent buffers locally and the server later fetches via
//! `GET /v1/events?since=<seq>`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::status::{JobKind, JobRecord, Trigger};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Monotonically increasing sequence number (per agent).
    pub seq: i64,
    pub ts: DateTime<Utc>,
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventKind {
    AgentStarted {
        version: String,
        restic_version: Option<String>,
        rclone_version: Option<String>,
    },
    AgentStopping,
    ConfigLoaded {
        rev: u64,
        epoch: u64,
        plans: usize,
    },
    ConfigRejected {
        error: String,
    },
    /// The machine was asleep (detected by a jump between wall clock and monotonic clock).
    Woke {
        slept_secs: u64,
    },
    JobStarted {
        job_id: i64,
        #[serde(default)]
        job_kind: JobKind,
        plan: String,
        target: String,
        trigger: Trigger,
        initial: bool,
    },
    JobFinished {
        job: JobRecord,
    },
    RepoInitialized {
        target: String,
        repository: String,
    },
    /// Paired with a fleet.
    Paired {
        fleet: String,
    },
    /// New repo password generated; it needs to go into the emergency kit.
    PasswordGenerated {
        target: String,
        path: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_shape() {
        let e = Event {
            seq: 7,
            ts: DateTime::from_timestamp(0, 0).unwrap(),
            kind: EventKind::Woke { slept_secs: 3600 },
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "woke");
        assert_eq!(v["seq"], 7);
        assert_eq!(v["slept_secs"], 3600);
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, e);
    }
}
