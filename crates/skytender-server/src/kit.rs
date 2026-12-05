//! Emergency kit: all repo passwords and rclone configs, password-encrypted for offline
//! storage. With it, every backup can be restored **without Skytender** using plain
//! restic/rclone.

use anyhow::{Context, Result};
use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use skytender_pki::sealed;
use skytender_proto::api::NodeSecrets;

use crate::State;
use crate::db::NodeState;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Kit {
    pub version: u32,
    pub created: DateTime<Utc>,
    pub fleet: String,
    pub server_id: String,
    pub nodes: Vec<KitNode>,
    /// Paired Nodes whose secrets haven't been collected yet.
    pub missing: Vec<String>,
    /// Central rclone.conf with the server's current tokens (for OAuth remotes like kDrive
    /// the Nodes only hold short-lived access tokens).
    #[serde(default)]
    pub rclone_config: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KitNode {
    pub secrets: NodeSecrets,
    pub collected_at: DateTime<Utc>,
}

pub fn build(st: &State) -> Result<Kit> {
    let fleet = st.fleet();
    let mut nodes = Vec::new();
    for (id, enc, at) in st.db.all_secrets()? {
        let plain = fleet.vault.decrypt(&enc).with_context(|| format!("secrets of {id}"))?;
        nodes.push(KitNode { secrets: serde_json::from_slice(&plain)?, collected_at: at });
    }
    let have: Vec<String> = nodes.iter().map(|n| n.secrets.node_id.clone()).collect();
    let missing = st
        .db
        .nodes()?
        .into_iter()
        .filter(|n| n.state == NodeState::Paired && !have.contains(&n.id))
        .map(|n| n.display_name().to_string())
        .collect();
    Ok(Kit {
        version: 1,
        created: Utc::now(),
        fleet: fleet.fingerprint(),
        server_id: fleet.server_id.clone(),
        nodes,
        missing,
        rclone_config: crate::rclone::full(st)?,
    })
}

pub fn export(st: &State, passphrase: &str) -> Result<Vec<u8>> {
    sealed::seal(passphrase, &serde_json::to_vec(&build(st)?)?)
}

pub fn open(bytes: &[u8], passphrase: &str) -> Result<Kit> {
    serde_json::from_slice(&sealed::open(passphrase, bytes)?).context("emergency kit unreadable")
}

/// Human-readable version for printing or for a password manager.
pub fn render(kit: &Kit) -> String {
    let mut s = String::new();
    s.push_str("skytender emergency kit\n=====================\n\n");
    s.push_str(&format!(
        "Created: {} · Fleet {} · Server {}\n\n",
        kit.created.with_timezone(&Local).format("%Y-%m-%d %H:%M"),
        kit.fleet,
        kit.server_id
    ));
    s.push_str(
        "Restore without Skytender (install restic and rclone):\n\
         \x20 1. Save the rclone config to a file, e.g. rclone.conf (the central one, otherwise the Node's)\n\
         \x20 2. export RCLONE_CONFIG=$PWD/rclone.conf\n\
         \x20 3. export RESTIC_PASSWORD='<password below>'\n\
         \x20 4. restic -r <repository below> snapshots\n\
         \x20 5. restic -r <repository below> restore latest --target /tmp/restore [--include /path]\n\
         Tokens (e.g. kDrive) may be stale: if so, run `rclone config reconnect <remote>:`.\n\n",
    );
    if let Some(c) = &kit.rclone_config {
        s.push_str("## Central rclone.conf (all managed Nodes, tokens from the server)\n");
        for l in c.lines() {
            s.push_str(&format!("   | {l}\n"));
        }
        s.push('\n');
    }
    if !kit.missing.is_empty() {
        s.push_str(&format!("WARNING – secrets are still missing for these Nodes: {}\n\n", kit.missing.join(", ")));
    }
    for n in &kit.nodes {
        let x = &n.secrets;
        s.push_str(&format!("## {} ({})\n", x.node_name, x.node_id));
        s.push_str(&format!("   collected: {}\n", n.collected_at.with_timezone(&Local).format("%Y-%m-%d %H:%M")));
        for r in &x.repos {
            s.push_str(&format!(
                "   Target {}\n     Repository: {}\n     Password:   {}\n",
                r.target,
                r.repository,
                r.password.as_deref().unwrap_or("(no repo created yet)")
            ));
        }
        match (&x.rclone_config_path, &x.rclone_config) {
            (Some(p), Some(c)) => {
                s.push_str(&format!("   rclone config ({p}):\n"));
                for l in c.lines() {
                    s.push_str(&format!("     | {l}\n"));
                }
            }
            (p, _) => s.push_str(&format!("   rclone config: not readable ({})\n", p.as_deref().unwrap_or("unknown"))),
        }
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use skytender_proto::api::RepoSecret;

    #[test]
    fn render_contains_everything() {
        let kit = Kit {
            version: 1,
            created: Utc::now(),
            fleet: "abcd".into(),
            server_id: "server-1".into(),
            nodes: vec![KitNode {
                secrets: NodeSecrets {
                    node_id: "n1".into(),
                    node_name: "server1".into(),
                    repos: vec![RepoSecret {
                        target: "pcloud".into(),
                        repository: "rclone:pcloud:restic/n1".into(),
                        password: Some("secret123".into()),
                    }],
                    rclone_config_path: Some("/root/.config/rclone/rclone.conf".into()),
                    rclone_config: Some("[pcloud]\ntype = pcloud".into()),
                },
                collected_at: Utc::now(),
            }],
            missing: vec!["laptop".into()],
            rclone_config: Some("[kdrive]\ntype = kdrive\ntoken = {\"refresh_token\":\"rt\"}".into()),
        };
        let t = render(&kit);
        for needle in [
            "server1 (n1)",
            "rclone:pcloud:restic/n1",
            "secret123",
            "| [pcloud]",
            "secrets are still missing for these Nodes: laptop",
            "restic -r",
            "Central rclone.conf",
            "| [kdrive]",
        ] {
            assert!(t.contains(needle), "{needle}");
        }
        let sealed = sealed::seal("passphrase long enough", &serde_json::to_vec(&kit).unwrap()).unwrap();
        assert_eq!(open(&sealed, "passphrase long enough").unwrap().nodes[0].secrets.node_name, "server1");
    }
}
