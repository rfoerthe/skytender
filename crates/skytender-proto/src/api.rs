//! Agent API (HTTPS, mTLS, JSON): types for agent and server.
//!
//! | Method | Path | Access |
//! |---|---|---|
//! | GET  | `/v1/info` | everyone (even without a client certificate) |
//! | POST | `/v1/pair/start`, `/v1/pair/finish` | unpaired only, client certificate required |
//! | GET  | `/v1/status` | role server/standby |
//! | GET  | `/v1/events?since=&limit=` | role server/standby |
//! | PUT  | `/v1/config` | role server (incl. central rclone.conf) |
//! | POST | `/v1/plans/{name}/run` | role server |
//! | POST | `/v1/maintenance/{target}/{kind}/run` | role server |
//! | GET  | `/v1/targets/{target}/snapshots` | role server/standby |
//! | GET  | `/v1/targets/{target}/snapshots/{id}/ls?path=` | role server/standby |
//! | GET  | `/v1/targets/{target}/plans/{plan}/reclaimable` | role server/standby |
//! | POST | `/v1/targets/{target}/plans/{plan}/delete-backups` | role server |
//! | POST | `/v1/restore` | role server |
//! | GET  | `/v1/secrets` | role server (repo passwords, rclone.conf for the emergency kit) |
//! | PUT  | `/v1/rclone/tokens` | role server (centrally refreshed OAuth access tokens) |
//! | GET  | `/v1/cert/csr`, PUT `/v1/cert` | role server (certificate renewal) |

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{Plan, Source, Target};
use crate::status::AgentStatus;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub node_id: String,
    pub node_name: String,
    pub version: String,
    pub os: String,
    pub paired: bool,
    /// Short fingerprint of the fleet CA (if paired).
    pub fleet: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairStartRequest {
    /// The server's SPAKE2 message (hex).
    pub spake: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairStartResponse {
    /// The agent's SPAKE2 message (hex).
    pub spake: String,
    /// HMAC(session key, "agent" ‖ FP(agent) ‖ FP(server)) (hex).
    pub confirm: String,
    pub csr_pem: String,
    pub node_id: String,
    pub node_name: String,
    pub os: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairFinishRequest {
    /// HMAC(session key, "server" ‖ FP(agent) ‖ FP(server)) (hex).
    pub confirm: String,
    pub ca_pem: String,
    pub cert_pem: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub message: String,
}

/// Server-managed config (replaces the targets, sources, plans and job settings
/// of the local `agent.toml`; identity and paths stay local).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ManagedConfig {
    pub epoch: u64,
    pub rev: u64,
    #[serde(default)]
    pub settings: ManagedSettings,
    #[serde(default)]
    pub targets: Vec<Target>,
    #[serde(default)]
    pub sources: Vec<Source>,
    #[serde(default)]
    pub plans: Vec<Plan>,
    /// SMTP for mails sent directly by the agent when no server is reachable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp: Option<SmtpConfig>,
    /// Centrally managed rclone config (contents of `rclone.conf`). The agent
    /// stores it in its state directory and uses it instead of a local one.
    /// `None`: no central config, the agent uses its local one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rclone_config: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManagedSettings {
    pub max_parallel_jobs: usize,
    #[serde(with = "humantime_serde")]
    pub retry_delay: Duration,
    pub max_retries: u32,
    /// The agent sends mail itself if no server has been around for this long and backups fail.
    #[serde(default = "default_fallback", with = "humantime_serde")]
    pub fallback_mail_after: Duration,
}

fn default_fallback() -> Duration {
    Duration::from_secs(24 * 3600)
}

impl Default for ManagedSettings {
    fn default() -> Self {
        ManagedSettings {
            max_parallel_jobs: 1,
            retry_delay: Duration::from_secs(1800),
            max_retries: 3,
            fallback_mail_after: default_fallback(),
        }
    }
}

/// SMTP access (server alerts and agent fallback).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    /// `starttls` (587), `tls` (465) or `none` (LAN only).
    pub security: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub password: String,
    pub from: String,
    /// Recipients, comma-separated.
    pub to: String,
}

impl SmtpConfig {
    pub fn configured(&self) -> bool {
        !self.host.is_empty() && !self.from.is_empty() && !self.to.is_empty()
    }
}

/// A node's secrets for the emergency kit (`GET /v1/secrets`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeSecrets {
    pub node_id: String,
    pub node_name: String,
    pub repos: Vec<RepoSecret>,
    /// Path and contents of the rclone config the agent uses.
    pub rclone_config_path: Option<String>,
    pub rclone_config: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RepoSecret {
    pub target: String,
    pub repository: String,
    /// `None`: the password file doesn't exist yet (repo never initialized).
    pub password: Option<String>,
}

/// Response to `GET /v1/status`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeStatus {
    pub agent: AgentStatus,
    /// `true` if the config comes from the server.
    pub managed: bool,
    /// Effective config (for adopting existing local plans), without the
    /// contents of rclone.conf (see `rclone_config_sha256`).
    pub config: ManagedConfig,
    /// rclone remotes configured on the node.
    pub remotes: Vec<String>,
    /// Highest event sequence number.
    pub last_event_seq: i64,
    /// Identifies the agent's database: a new one counts jobs and events from 1 again.
    /// Empty: agent doesn't report it yet (< 1.6.0).
    #[serde(default)]
    pub event_log_id: String,
    /// Highest epoch the agent has accepted.
    pub seen_epoch: u64,
    /// SHA-256 of the rclone.conf last taken over from the server (`None`: no central one).
    #[serde(default)]
    pub rclone_config_sha256: Option<String>,
    /// SHA-256 of each centrally refreshed OAuth token the agent holds (remote → checksum
    /// of the token JSON from [`RcloneTokens`]). `None`: agent doesn't know this yet (< 0.3.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rclone_tokens: Option<BTreeMap<String, String>>,
    /// SHA-256 over the secrets (the server only refetches them when they change).
    #[serde(default)]
    pub secrets_fingerprint: String,
    /// Expiry of the agent certificate (Unix seconds); the server renews it in time.
    #[serde(default)]
    pub cert_not_after: Option<i64>,
    /// The agent can delete all backups of a plan (`delete-backups`, `reclaimable`).
    #[serde(default)]
    pub deletes_backups: bool,
}

/// `PUT /v1/rclone/tokens`: OAuth tokens the server refreshes centrally.
///
/// Providers like kDrive issue a new refresh token on every refresh and invalidate
/// the old one, so several nodes sharing one token keep invalidating each other.
/// That's why only the server holds the refresh token. The agents get the current
/// access token **without** a refresh token (remote → token JSON as in rclone.conf)
/// and write it into their rclone.conf; a running rclone rereads it there as soon
/// as its own expires.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RcloneTokens {
    pub tokens: BTreeMap<String, String>,
}

/// `GET /v1/cert/csr` → new CSR (same key); `PUT /v1/cert` ← signed certificate.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CertRenewal {
    pub pem: String,
}

/// Minimum restic version (exit codes 10/11/12, `--json` for restore/check).
pub const MIN_RESTIC: (u32, u32) = (0, 17);

/// "restic 0.20.0 compiled with …" → (0, 20).
pub fn restic_version(s: &str) -> Option<(u32, u32)> {
    let v = s.split_whitespace().nth(1)?;
    let mut it = v.trim_start_matches('v').split('.');
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

/// 409 response to `PUT /v1/config`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfigConflict {
    pub message: String,
    pub epoch: u64,
    pub rev: u64,
    pub seen_epoch: u64,
}

/// Snapshot from `restic snapshots --json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotInfo {
    pub id: String,
    pub short_id: String,
    pub time: chrono::DateTime<chrono::Utc>,
    pub hostname: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub summary: Option<SnapshotSummary>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotSummary {
    #[serde(default)]
    pub total_files_processed: u64,
    #[serde(default)]
    pub total_bytes_processed: u64,
    #[serde(default)]
    pub data_added: u64,
}

impl SnapshotInfo {
    /// Plan name from the `plan:<name>` tag.
    pub fn plan(&self) -> Option<&str> {
        self.tags.iter().find_map(|t| t.strip_prefix("plan:"))
    }
}

/// What deleting all backups of a plan would free (`restic forget --prune --dry-run`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Reclaimable {
    /// Snapshots of the plan.
    pub snapshots: usize,
    /// Bytes the repo shrinks by. Data that other plans' snapshots also use doesn't count.
    /// `None`: this restic doesn't report it.
    pub freed: Option<u64>,
    /// Size of the repo afterwards.
    pub remaining: Option<u64>,
}

/// Entry from `restic ls --json` (one level).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LsEntry {
    pub name: String,
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub size: Option<u64>,
    pub mtime: Option<chrono::DateTime<chrono::Utc>>,
}

/// Restore request for the node.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RestoreRequest {
    pub target: String,
    pub snapshot: String,
    /// Absolute paths in the snapshot (files or directories); `/` = everything.
    pub include: Vec<String>,
    /// Destination directory; `None` = new folder in the agent's restore directory.
    pub destination: Option<String>,
    /// `never` (default), `if-newer`, `if-changed` or `always`.
    #[serde(default = "default_overwrite")]
    pub overwrite: String,
}

fn default_overwrite() -> String {
    "never".into()
}

pub const OVERWRITE_MODES: [&str; 4] = ["never", "if-newer", "if-changed", "always"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_restic_version() {
        assert_eq!(restic_version("restic 0.20.0 compiled with go1.27.4 on darwin/arm64"), Some((0, 20)));
        assert_eq!(restic_version("restic 0.14.0 compiled with go1.19.8 on linux/amd64"), Some((0, 14)));
        assert!(restic_version("restic 0.14.0 x").unwrap() < MIN_RESTIC);
        assert_eq!(restic_version("garbage"), None);
    }
}
