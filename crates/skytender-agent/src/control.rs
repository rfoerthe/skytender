//! Local control channel: Unix socket in the state directory (mode 0600),
//! one JSON line in, one back. Used by `skytender agent status|run-now|cancel|reload`.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use skytender_proto::api::{ConfigConflict, ManagedConfig, NodeStatus};
use skytender_proto::status::AgentStatus;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Status,
    RunNow {
        plans: Vec<String>,
    },
    /// Cancel a running job (by job ID or plan/task key); a queued plan is just dropped from the queue.
    /// A cancelled backup removes the data it uploaded from the target.
    Cancel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<String>,
    },
    Reload,
    /// Status for the server (including effective configuration and remotes).
    NodeStatus,
    /// Apply a configuration from the server (with rev/epoch fencing).
    ApplyConfig {
        config: Box<ManagedConfig>,
    },
    /// Pairing completed (for mDNS and events).
    Paired {
        fleet: String,
    },
    /// Queue a restore.
    Restore {
        request: Box<skytender_proto::api::RestoreRequest>,
    },
    /// Delete all backups of a plan from a target (the plan itself is the server's business).
    DeleteBackups {
        plan: String,
        target: String,
    },
    /// Access details for a repo (for the snapshot list and browser).
    RepoAccess {
        target: String,
    },
    /// Repo passwords and rclone config (emergency kit).
    Secrets,
    /// Accept centrally refreshed OAuth tokens from the server.
    RcloneTokens {
        tokens: std::collections::BTreeMap<String, String>,
    },
}

/// Tools and repo of a target (local only: control socket and API process).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RepoAccess {
    pub tools: crate::restic::Tools,
    pub repo: crate::restic::Repo,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Stale rev/epoch (→ HTTP 409).
    Conflict,
    /// Invalid configuration (→ HTTP 422).
    Invalid,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<AgentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<Box<NodeStatus>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ErrorKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<ConfigConflict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<Box<RepoAccess>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<Box<skytender_proto::api::NodeSecrets>>,
}

impl Response {
    pub fn ok(msg: impl Into<String>) -> Self {
        Response { ok: true, message: Some(msg.into()), ..Default::default() }
    }
    pub fn err(msg: impl Into<String>) -> Self {
        Response { ok: false, message: Some(msg.into()), ..Default::default() }
    }
}

pub type ControlMsg = (Request, oneshot::Sender<Response>);

/// `sun_path` only holds 104 bytes on macOS (108 on Linux). For longer paths the
/// process changes into the socket's directory and uses the relative name.
/// All other agent paths are already absolute at this point.
fn sun_path(path: &Path) -> Result<std::path::PathBuf> {
    if path.as_os_str().len() < 100 {
        return Ok(path.to_path_buf());
    }
    let dir = path.parent().context("socket path has no directory")?;
    std::env::set_current_dir(dir).with_context(|| format!("changing into {}", dir.display()))?;
    Ok(path.file_name().context("socket path has no file name")?.into())
}

/// Binds the socket. Fails if an agent is already listening on it.
pub fn bind(path: &Path) -> Result<UnixListener> {
    let path = &sun_path(path)?;
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            bail!("agent is already running (socket {} is active)", path.display());
        }
        std::fs::remove_file(path).with_context(|| format!("removing stale socket {}", path.display()))?;
    }
    let l = UnixListener::bind(path).with_context(|| format!("binding socket {}", path.display()))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

pub async fn serve(listener: UnixListener, tx: mpsc::Sender<ControlMsg>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let tx = tx.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle(stream, tx).await {
                        tracing::debug!("control connection: {e:#}");
                    }
                });
            }
            Err(e) => {
                tracing::warn!("control socket accept: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

async fn handle(stream: UnixStream, tx: mpsc::Sender<ControlMsg>) -> Result<()> {
    let (r, mut w) = stream.into_split();
    let mut line = String::new();
    BufReader::new(r).take(64 * 1024).read_line(&mut line).await?;
    let resp = match serde_json::from_str::<Request>(line.trim()) {
        Ok(req) => {
            let (otx, orx) = oneshot::channel();
            tx.send((req, otx)).await.context("daemon has stopped")?;
            orx.await.unwrap_or_else(|_| Response::err("daemon has stopped"))
        }
        Err(e) => Response::err(format!("invalid request: {e}")),
    };
    let mut out = serde_json::to_vec(&resp)?;
    out.push(b'\n');
    w.write_all(&out).await?;
    Ok(())
}

use tokio::io::AsyncReadExt as _;

/// Client side.
pub async fn request(path: &Path, req: &Request) -> Result<Response> {
    let shown = path.display().to_string();
    let path = &sun_path(path)?;
    let fut = async {
        let stream = UnixStream::connect(path).await.with_context(|| {
            format!("cannot reach the agent via {shown} (is `skytender agent run` running? permissions?)")
        })?;
        let (r, mut w) = stream.into_split();
        let mut msg = serde_json::to_vec(req)?;
        msg.push(b'\n');
        w.write_all(&msg).await?;
        let mut line = String::new();
        BufReader::new(r).read_line(&mut line).await?;
        serde_json::from_str::<Response>(line.trim()).context("unreadable response from the agent")
    };
    tokio::time::timeout(Duration::from_secs(15), fut).await.context("agent is not responding")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn roundtrip_and_single_instance() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("a.sock");
        let l = bind(&sock).unwrap();
        assert!(bind(&sock).is_err(), "a second instance must fail");
        let (tx, mut rx) = mpsc::channel::<ControlMsg>(4);
        tokio::spawn(serve(l, tx));
        tokio::spawn(async move {
            while let Some((req, reply)) = rx.recv().await {
                let _ = reply.send(Response::ok(format!("{req:?}")));
            }
        });
        let r = request(&sock, &Request::RunNow { plans: vec!["x".into()] }).await.unwrap();
        assert!(r.ok);
        assert!(r.message.unwrap().contains("RunNow"));
    }

    #[test]
    fn stale_socket_is_replaced() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("a.sock");
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async { bind(&sock).unwrap() });
    }
}
