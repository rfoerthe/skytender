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

/// The secrets one node has reported, `None` until it has.
pub fn node(st: &State, node_id: &str) -> Result<Option<NodeSecrets>> {
    let Some(enc) = st.db.secrets(node_id)? else { return Ok(None) };
    let plain = st.fleet().vault.decrypt(&enc).with_context(|| format!("secrets of {node_id}"))?;
    Ok(Some(serde_json::from_slice(&plain)?))
}

/// A plain restic command for a plan's repo, to run on the node itself (the agent's rclone
/// config and repo password), in two versions: `command` with the password, `masked` without.
#[derive(Clone, Debug, PartialEq)]
pub struct ResticCommand {
    pub command: String,
    pub masked: String,
}

/// `restic ls` of the plan's newest snapshot. Several plans can share a repo (same node and
/// target), so the snapshot is picked by the `plan:<name>` tag the agent sets. The command
/// starts with a space, which keeps it out of the shell history (bash `ignorespace`, zsh
/// `HIST_IGNORE_SPACE`). It empties `RESTIC_PASSWORD_FILE` and `RESTIC_PASSWORD_COMMAND`:
/// restic prefers both to `RESTIC_PASSWORD`, so a root shell set up for another repo would
/// otherwise make it fail with "wrong password" (`-r` already beats `RESTIC_REPOSITORY`).
/// Errs with a message for the user when the node hasn't reported the repo or its password yet.
pub fn restic_ls(secrets: &NodeSecrets, target: &str, plan: &str) -> Result<ResticCommand, String> {
    let repo = secrets
        .repos
        .iter()
        .find(|r| r.target == target)
        .ok_or_else(|| format!("{} hasn't reported a repo on target {target} yet.", secrets.node_name))?;
    let password = repo
        .password
        .as_deref()
        .ok_or_else(|| format!("The repo on {target} hasn't been created yet – the plan's first backup creates it."))?;
    let config =
        secrets.rclone_config_path.as_deref().map(|p| format!("RCLONE_CONFIG={} ", sh_quote(p))).unwrap_or_default();
    let rest =
        format!("restic -r {} ls latest --tag {}", sh_quote(&repo.repository), sh_quote(&format!("plan:{plan}")));
    Ok(ResticCommand {
        command: format!(" {config}{NO_OTHER_PASSWORD}RESTIC_PASSWORD={} {rest}", sh_quote_always(password)),
        masked: format!(" {config}{NO_OTHER_PASSWORD}RESTIC_PASSWORD='••••••••' {rest}"),
    })
}

/// Clears the password sources restic would use instead of `RESTIC_PASSWORD`.
const NO_OTHER_PASSWORD: &str = "RESTIC_PASSWORD_FILE= RESTIC_PASSWORD_COMMAND= ";

/// Quotes a word for POSIX shells, only where needed.
fn sh_quote(s: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !s.is_empty() && s.chars().all(plain) { s.to_string() } else { sh_quote_always(s) }
}

/// Single quotes, with each `'` written as `'\''`.
fn sh_quote_always(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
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

    fn secrets(password: Option<&str>, rclone_config_path: Option<&str>) -> NodeSecrets {
        NodeSecrets {
            node_id: "n1".into(),
            node_name: "bambi".into(),
            repos: vec![RepoSecret {
                target: "local".into(),
                repository: "rclone::local:/var/tmp/cb/n1".into(),
                password: password.map(Into::into),
            }],
            rclone_config_path: rclone_config_path.map(Into::into),
            rclone_config: None,
        }
    }

    #[test]
    fn restic_ls_command() {
        let s = secrets(Some("it's s3cret $HOME"), Some("/var/lib/skytender/rclone.conf"));
        let c = restic_ls(&s, "local", "home-local").unwrap();
        assert_eq!(
            c.command,
            r" RCLONE_CONFIG=/var/lib/skytender/rclone.conf RESTIC_PASSWORD_FILE= RESTIC_PASSWORD_COMMAND= RESTIC_PASSWORD='it'\''s s3cret $HOME' restic -r rclone::local:/var/tmp/cb/n1 ls latest --tag plan:home-local"
        );
        assert_eq!(
            c.masked,
            " RCLONE_CONFIG=/var/lib/skytender/rclone.conf RESTIC_PASSWORD_FILE= RESTIC_PASSWORD_COMMAND= RESTIC_PASSWORD='••••••••' restic -r rclone::local:/var/tmp/cb/n1 ls latest --tag plan:home-local"
        );
        // No known rclone config: restic/rclone fall back to the default one.
        let c = restic_ls(&secrets(Some("pw"), None), "local", "p").unwrap();
        assert!(
            c.command.starts_with(" RESTIC_PASSWORD_FILE= RESTIC_PASSWORD_COMMAND= RESTIC_PASSWORD='pw' restic"),
            "{}",
            c.command
        );
        // Paths with spaces get quoted.
        let c = restic_ls(&secrets(Some("pw"), Some("/Users/a b/rclone.conf")), "local", "p").unwrap();
        assert!(c.command.starts_with(" RCLONE_CONFIG='/Users/a b/rclone.conf' "), "{}", c.command);
    }

    #[test]
    fn restic_ls_needs_repo_and_password() {
        assert!(restic_ls(&secrets(None, None), "local", "p").unwrap_err().contains("hasn't been created yet"));
        assert!(restic_ls(&secrets(Some("pw"), None), "kdrive", "p").unwrap_err().contains("bambi hasn't reported"));
    }
}
