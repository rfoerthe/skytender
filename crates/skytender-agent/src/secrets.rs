//! A node's secrets for the emergency kit: repo passwords and rclone config.

use std::path::PathBuf;

use skytender_proto::api::{NodeSecrets, RepoSecret};
use tokio::process::Command;

use crate::config::Loaded;

/// Path of the rclone config that restic/rclone actually use.
pub async fn rclone_config_path(cfg: &Loaded) -> Option<PathBuf> {
    if let Some(p) = &cfg.rclone_config {
        return Some(p.clone());
    }
    let out = Command::new(&cfg.rclone).args(["config", "file"]).output().await.ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with('/'))
        .map(PathBuf::from)
}

pub async fn collect(cfg: &Loaded) -> NodeSecrets {
    let repos = cfg
        .cfg
        .targets
        .iter()
        .map(|t| RepoSecret {
            target: t.name.clone(),
            repository: t.repository(&cfg.cfg.node_id),
            password: std::fs::read_to_string(cfg.password_file(t)).ok().map(|s| s.trim().to_string()),
        })
        .collect();
    let path = rclone_config_path(cfg).await;
    // Central rclone.conf: the server version, not the file – the agent keeps writing
    // short-lived access tokens into the file (otherwise the fingerprint would change constantly).
    // The full version with the refresh token is in the server's emergency kit.
    let content = match &cfg.managed_rclone {
        Some(c) => Some(c.clone()),
        None => path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()),
    };
    NodeSecrets {
        node_id: cfg.cfg.node_id.clone(),
        node_name: cfg.cfg.node_name.clone(),
        repos,
        rclone_config_path: path.map(|p| p.display().to_string()),
        rclone_config: content,
    }
}

/// SHA-256 over the secrets – changes as soon as a password or token is new.
pub fn fingerprint(s: &NodeSecrets) -> String {
    hex::encode(skytender_pki::fingerprint(&serde_json::to_vec(s).unwrap_or_default()))
}
