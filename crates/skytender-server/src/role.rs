//! Role of this server instance (`<data>/role.json`, not replicated).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use skytender_agent::config::write_private_file;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Manages the agents (pushes config, pairs, collects secrets).
    #[default]
    Active,
    /// Replicates the active server's DB, queries agents read-only, and alerts
    /// when the active server goes down. Becomes active via promotion.
    Standby,
    /// Was active, but another server has a higher epoch → read-only now.
    Fenced,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Active => "active",
            Mode::Standby => "Standby",
            Mode::Fenced => "fenced",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RoleFile {
    pub mode: Mode,
    /// Standby: server API of the active server (`host:8444`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica_source: Option<String>,
    /// Standby: server ID of the active server (TLS name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica_server_id: Option<String>,
    /// Standby: replication interval in seconds (default 300).
    #[serde(default = "default_replica_secs")]
    pub replica_secs: u64,
    /// Standby: alert when the active server has been unreachable this long (default 900 s).
    #[serde(default = "default_active_alert_secs")]
    pub active_alert_secs: u64,
    /// Fenced: epoch reported by the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fenced_by_epoch: Option<u64>,
}

fn default_replica_secs() -> u64 {
    300
}
fn default_active_alert_secs() -> u64 {
    900
}

fn path(data: &Path) -> PathBuf {
    data.join("role.json")
}

impl RoleFile {
    pub fn load(data: &Path) -> Result<Self> {
        match std::fs::read(path(data)) {
            Ok(b) => serde_json::from_slice(&b).context("role.json is corrupt"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(RoleFile {
                replica_secs: default_replica_secs(),
                active_alert_secs: default_active_alert_secs(),
                ..Default::default()
            }),
            Err(e) => Err(e).context("reading role.json"),
        }
    }

    pub fn save(&self, data: &Path) -> Result<()> {
        write_private_file(&path(data), &serde_json::to_vec_pretty(self)?)
    }
}
