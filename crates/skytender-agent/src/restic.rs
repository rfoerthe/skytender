//! restic as a child process: invocation, JSON parsing, exit codes.
//!
//! Secrets never end up on the command line: the password comes via
//! `RESTIC_PASSWORD_FILE` (file 0600), the rclone config via `RCLONE_CONFIG`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use skytender_proto::status::Progress;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;

/// restic exit codes (restic ≥ 0.17).
pub mod exit {
    pub const OK: i32 = 0;
    pub const FATAL: i32 = 1;
    pub const INCOMPLETE: i32 = 3;
    pub const REPO_MISSING: i32 = 10;
    pub const LOCKED: i32 = 11;
    pub const WRONG_PASSWORD: i32 = 12;
    pub const INTERRUPTED: i32 = 130;

    pub fn describe(code: i32) -> &'static str {
        match code {
            OK => "ok",
            FATAL => "error",
            INCOMPLETE => "snapshot incomplete (files unreadable)",
            REPO_MISSING => "repo does not exist",
            LOCKED => "repo locked",
            WRONG_PASSWORD => "wrong repo password",
            INTERRUPTED => "interrupted",
            _ => "unknown exit code",
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, Deserialize)]
pub struct Tools {
    pub restic: PathBuf,
    pub rclone: PathBuf,
    pub rclone_config: Option<PathBuf>,
    pub cache_dir: PathBuf,
}

#[derive(Clone, Debug, serde::Serialize, Deserialize)]
pub struct Repo {
    pub repository: String,
    pub password_file: PathBuf,
    pub connections: u32,
}

#[derive(Clone, Debug, Default)]
pub struct BackupRequest {
    pub paths: Vec<String>,
    pub exclude_file: Option<PathBuf>,
    pub exclude_caches: bool,
    pub one_file_system: bool,
    pub host: String,
    pub tags: Vec<String>,
    pub limit_upload_kib: Option<u32>,
    pub limit_download_kib: Option<u32>,
    /// Keep the machine awake during the run.
    pub keep_awake: bool,
}

/// Final summary line of `restic backup --json`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Summary {
    #[serde(default)]
    pub files_new: u64,
    #[serde(default)]
    pub files_changed: u64,
    #[serde(default)]
    pub files_unmodified: u64,
    #[serde(default)]
    pub data_added: u64,
    pub data_added_packed: Option<u64>,
    #[serde(default)]
    pub total_files_processed: u64,
    #[serde(default)]
    pub total_bytes_processed: u64,
    #[serde(default)]
    pub total_duration: f64,
    pub snapshot_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StatusLine {
    #[serde(default)]
    seconds_elapsed: u64,
    seconds_remaining: Option<u64>,
    #[serde(default)]
    percent_done: f64,
    #[serde(default)]
    total_files: u64,
    #[serde(default)]
    files_done: u64,
    #[serde(default)]
    total_bytes: u64,
    #[serde(default)]
    bytes_done: u64,
    #[serde(default)]
    current_files: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "message_type", rename_all = "snake_case")]
enum Message {
    Status(StatusLine),
    Summary(Summary),
    Error {
        #[serde(default)]
        error: serde_json::Value,
        #[serde(default)]
        item: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Clone, Debug, Default)]
pub struct BackupOutcome {
    /// `None`: process was terminated by a signal.
    pub exit_code: Option<i32>,
    pub summary: Option<Summary>,
    /// Retries reported by restic (backend errors, e.g. kDrive 5xx).
    pub retries: u32,
    pub file_errors: u32,
    pub error_samples: Vec<String>,
    /// Last non-JSON lines from stderr.
    pub stderr_tail: Vec<String>,
    pub cancelled: bool,
}

impl BackupOutcome {
    /// Short error description from stderr (Fatal lines preferred).
    pub fn error_text(&self) -> Option<String> {
        let fatal: Vec<&str> =
            self.stderr_tail.iter().map(String::as_str).filter(|l| l.contains("Fatal") || l.contains("error")).collect();
        let lines: Vec<&str> = if fatal.is_empty() {
            self.stderr_tail.iter().rev().take(3).rev().map(String::as_str).collect()
        } else {
            fatal.into_iter().rev().take(3).rev().collect()
        };
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

const STDERR_TAIL: usize = 30;
const ERROR_SAMPLES: usize = 10;
const STOP_GRACE: Duration = Duration::from_secs(30);

impl Tools {
    fn command(&self, repo: &Repo) -> Command {
        let mut c = Command::new(&self.restic);
        c.arg("-r")
            .arg(&repo.repository)
            .arg("-o")
            .arg(format!("rclone.program={}", self.rclone.display()))
            .arg("-o")
            .arg(format!("rclone.connections={}", repo.connections))
            .arg("--cache-dir")
            .arg(&self.cache_dir)
            .env_remove("RESTIC_PASSWORD")
            .env_remove("RESTIC_PASSWORD_COMMAND")
            .env_remove("RESTIC_REPOSITORY")
            .env_remove("RESTIC_REPOSITORY_FILE")
            .env("RESTIC_PASSWORD_FILE", &repo.password_file)
            // JSON status line every 5 s instead of 60×/s
            .env("RESTIC_PROGRESS_FPS", "0.2")
            .stdin(Stdio::null());
        if let Some(rc) = &self.rclone_config {
            c.env("RCLONE_CONFIG", rc);
        }
        c
    }

    /// Short restic call without progress (init, unlock …).
    async fn simple(&self, repo: &Repo, args: &[&str]) -> Result<(i32, String)> {
        let out = self
            .command(repo)
            .args(args)
            .output()
            .await
            .with_context(|| format!("starting {}", self.restic.display()))?;
        let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stdout));
        Ok((out.status.code().unwrap_or(-1), text.trim().to_string()))
    }

    /// Creates a new repo. Fails with `RepoExists` if there's already one there.
    pub async fn init(&self, repo: &Repo) -> Result<(), InitError> {
        let (code, text) = self.simple(repo, &["init"]).await.map_err(|e| InitError::Other(e.to_string()))?;
        match code {
            0 => Ok(()),
            _ if text.contains("already exists") || text.contains("already initialized") => {
                Err(InitError::RepoExists)
            }
            _ => Err(InitError::Other(last_lines(&text, 3))),
        }
    }

    /// Removes stale locks (restic only removes locks of dead/old processes).
    pub async fn unlock(&self, repo: &Repo) -> Result<()> {
        let (code, text) = self.simple(repo, &["unlock"]).await?;
        if code != 0 {
            bail!("restic unlock: {}", last_lines(&text, 3));
        }
        Ok(())
    }

    /// `restic backup --json` with progress; `cancel` = true → SIGINT, SIGKILL after 30 s.
    pub async fn backup<F>(
        &self,
        repo: &Repo,
        req: &BackupRequest,
        mut on_progress: F,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<BackupOutcome>
    where
        F: FnMut(Progress) + Send,
    {
        let mut cmd = self.command(repo);
        cmd.arg("backup").arg("--json").arg("--host").arg(&req.host);
        if req.exclude_caches {
            cmd.arg("--exclude-caches");
        }
        if req.one_file_system {
            cmd.arg("--one-file-system");
        }
        if let Some(f) = &req.exclude_file {
            cmd.arg("--exclude-file").arg(f);
        }
        for t in &req.tags {
            cmd.arg("--tag").arg(t);
        }
        if let Some(k) = req.limit_upload_kib {
            cmd.arg("--limit-upload").arg(k.to_string());
        }
        if let Some(k) = req.limit_download_kib {
            cmd.arg("--limit-download").arg(k.to_string());
        }
        cmd.arg("--").args(&req.paths);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let mut child = cmd.spawn().with_context(|| format!("starting {}", self.restic.display()))?;
        let pid = child.id();
        let _awake = if req.keep_awake { pid.and_then(crate::platform::keep_awake) } else { None };

        let mut stdout = BufReader::new(child.stdout.take().context("stdout missing")?).lines();
        let mut stderr = BufReader::new(child.stderr.take().context("stderr missing")?).lines();
        let mut out = BackupOutcome::default();
        let (mut out_open, mut err_open, mut cancel_open) = (true, true, true);
        let mut kill_at: Option<tokio::time::Instant> = None;

        if *cancel.borrow() {
            signal(pid, libc::SIGINT);
            out.cancelled = true;
            kill_at = Some(tokio::time::Instant::now() + STOP_GRACE);
        }

        while out_open || err_open {
            let deadline = kill_at.unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600));
            tokio::select! {
                line = stdout.next_line(), if out_open => match line {
                    Ok(Some(l)) => handle_line(&l, &mut out, &mut on_progress, false),
                    _ => out_open = false,
                },
                line = stderr.next_line(), if err_open => match line {
                    Ok(Some(l)) => handle_line(&l, &mut out, &mut on_progress, true),
                    _ => err_open = false,
                },
                changed = cancel.changed(), if cancel_open => match changed {
                    Ok(()) if *cancel.borrow() && !out.cancelled => {
                        tracing::info!(pid, "Cancellation requested: sending SIGINT to restic");
                        signal(pid, libc::SIGINT);
                        out.cancelled = true;
                        kill_at = Some(tokio::time::Instant::now() + STOP_GRACE);
                    }
                    Ok(()) => {}
                    Err(_) => cancel_open = false,
                },
                _ = tokio::time::sleep_until(deadline), if kill_at.is_some() => {
                    tracing::warn!(pid, "restic not responding to SIGINT: SIGKILL");
                    let _ = child.start_kill();
                    kill_at = None;
                }
            }
        }
        let status = child.wait().await.context("waiting for restic")?;
        out.exit_code = status.code();
        Ok(out)
    }
}

/// Result of a restic run with JSON output (maintenance, restore).
#[derive(Clone, Debug, Default)]
pub struct JsonRun {
    pub exit_code: Option<i32>,
    /// Last line with `message_type: summary`.
    pub summary: Option<serde_json::Value>,
    pub stderr_tail: Vec<String>,
    /// Messages with `message_type: error`/`exit_error` (e.g. from `check`).
    pub json_errors: Vec<String>,
    pub cancelled: bool,
}

impl JsonRun {
    pub fn error_text(&self) -> String {
        if !self.json_errors.is_empty() {
            // first error message, restic's repair hint, final Fatal text
            let mut parts: Vec<&str> = vec![self.json_errors[0].as_str()];
            parts.extend(self.json_errors.iter().filter(|m| m.contains("restic repair")).map(String::as_str));
            if let Some(last) = self.json_errors.last().filter(|l| l.starts_with("Fatal")) {
                parts.push(last);
            }
            parts.dedup();
            return parts.join(" · ");
        }
        let fatal: Vec<&str> =
            self.stderr_tail.iter().map(String::as_str).filter(|l| l.contains("Fatal") || l.contains("error")).collect();
        let lines: Vec<&str> = if fatal.is_empty() { self.stderr_tail.iter().map(String::as_str).collect() } else { fatal };
        lines[lines.len().saturating_sub(3)..].join("\n")
    }
}

impl Tools {
    /// Runs restic with `args` (+ `--json`), passes every JSON line to `on_json`
    /// and aborts on `cancel` via SIGINT (SIGKILL after 30 s).
    pub async fn run_json<F>(
        &self,
        repo: &Repo,
        args: &[String],
        keep_awake: bool,
        mut on_json: F,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<JsonRun>
    where
        F: FnMut(&serde_json::Value) + Send,
    {
        let mut cmd = self.command(repo);
        cmd.args(args).arg("--json").stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().with_context(|| format!("starting {}", self.restic.display()))?;
        let pid = child.id();
        let _awake = if keep_awake { pid.and_then(crate::platform::keep_awake) } else { None };
        let mut stdout = BufReader::new(child.stdout.take().context("stdout missing")?).lines();
        let mut stderr = BufReader::new(child.stderr.take().context("stderr missing")?).lines();
        let mut out = JsonRun::default();
        let (mut out_open, mut err_open, mut cancel_open) = (true, true, true);
        let mut kill_at: Option<tokio::time::Instant> = None;
        if *cancel.borrow() {
            signal(pid, libc::SIGINT);
            out.cancelled = true;
            kill_at = Some(tokio::time::Instant::now() + STOP_GRACE);
        }
        let mut handle = |line: &str, is_err: bool, out: &mut JsonRun| {
            let t = line.trim();
            if (t.starts_with('{') || t.starts_with('['))
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(t)
            {
                match v.get("message_type").and_then(|m| m.as_str()) {
                    Some("summary") => out.summary = Some(v.clone()),
                    Some("error") | Some("exit_error") if out.json_errors.len() < 20 => {
                        let msg = v
                            .get("message")
                            .and_then(|m| m.as_str())
                            .or_else(|| v.pointer("/error/message").and_then(|m| m.as_str()))
                            .unwrap_or_default();
                        let msg = msg.split("\n").map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" / ");
                        if !msg.is_empty() {
                            out.json_errors.push(msg);
                        }
                    }
                    _ => {}
                }
                on_json(&v);
                return;
            }
            if is_err && !t.is_empty() {
                if out.stderr_tail.len() == STDERR_TAIL {
                    out.stderr_tail.remove(0);
                }
                out.stderr_tail.push(t.to_string());
            }
        };
        while out_open || err_open {
            let deadline = kill_at.unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600));
            tokio::select! {
                line = stdout.next_line(), if out_open => match line {
                    Ok(Some(l)) => handle(&l, false, &mut out),
                    _ => out_open = false,
                },
                line = stderr.next_line(), if err_open => match line {
                    Ok(Some(l)) => handle(&l, true, &mut out),
                    _ => err_open = false,
                },
                changed = cancel.changed(), if cancel_open => match changed {
                    Ok(()) if *cancel.borrow() && !out.cancelled => {
                        signal(pid, libc::SIGINT);
                        out.cancelled = true;
                        kill_at = Some(tokio::time::Instant::now() + STOP_GRACE);
                    }
                    Ok(()) => {}
                    Err(_) => cancel_open = false,
                },
                _ = tokio::time::sleep_until(deadline), if kill_at.is_some() => {
                    let _ = child.start_kill();
                    kill_at = None;
                }
            }
        }
        out.exit_code = child.wait().await.context("waiting for restic")?.code();
        Ok(out)
    }

    /// Short restic call with JSON on stdout (`--no-lock` for read-only access).
    async fn query_json(&self, repo: &Repo, args: &[&str]) -> Result<String> {
        let out = self
            .command(repo)
            .args(args)
            .arg("--json")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .with_context(|| format!("starting {}", self.restic.display()))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("restic {}: {}", args.first().unwrap_or(&""), last_lines(&err, 3));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Snapshot list, newest first.
    pub async fn snapshots(&self, repo: &Repo) -> Result<Vec<skytender_proto::api::SnapshotInfo>> {
        let text = self.query_json(repo, &["--no-lock", "snapshots"]).await?;
        let mut v: Vec<skytender_proto::api::SnapshotInfo> =
            serde_json::from_str(text.trim()).context("restic snapshots: unreadable output")?;
        v.sort_by_key(|s| std::cmp::Reverse(s.time));
        Ok(v)
    }

    /// One directory level of a snapshot.
    pub async fn ls(&self, repo: &Repo, snapshot: &str, path: &str) -> Result<Vec<skytender_proto::api::LsEntry>> {
        if !path.starts_with('/') {
            bail!("path must be absolute");
        }
        let text = self.query_json(repo, &["--no-lock", "ls", snapshot, path]).await?;
        Ok(parse_ls(&text, path))
    }
}

/// `restic ls --json`: the first line is the snapshot, then the nodes; the requested
/// directory itself is left out. Directories first, then by name.
pub fn parse_ls(text: &str, path: &str) -> Vec<skytender_proto::api::LsEntry> {
    let mut out: Vec<skytender_proto::api::LsEntry> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v.get("struct_type").and_then(|s| s.as_str()) == Some("node"))
        .filter_map(|v| serde_json::from_value::<skytender_proto::api::LsEntry>(v).ok())
        .filter(|e| e.path.trim_end_matches('/') != path.trim_end_matches('/') || path == "/" && e.path != "/")
        .collect();
    out.sort_by(|a, b| (b.kind == "dir").cmp(&(a.kind == "dir")).then_with(|| a.name.cmp(&b.name)));
    out
}

/// Number of removed snapshots from `restic forget --json`.
pub fn forget_removed(text: &str) -> usize {
    serde_json::from_str::<serde_json::Value>(text.trim())
        .ok()
        .and_then(|v| v.as_array().cloned())
        .map(|groups| {
            groups.iter().map(|g| g.get("remove").and_then(|r| r.as_array()).map_or(0, |r| r.len())).sum()
        })
        .unwrap_or(0)
}

fn signal(pid: Option<u32>, sig: libc::c_int) {
    if let Some(pid) = pid {
        // SAFETY: kill(2) with the PID of our own child process
        unsafe {
            libc::kill(pid as libc::pid_t, sig);
        }
    }
}

fn handle_line<F: FnMut(Progress)>(line: &str, out: &mut BackupOutcome, on_progress: &mut F, from_stderr: bool) {
    let trimmed = line.trim();
    if trimmed.starts_with('{') {
        match serde_json::from_str::<Message>(trimmed) {
            Ok(Message::Status(s)) => {
                on_progress(Progress {
                    percent_done: s.percent_done,
                    bytes_done: s.bytes_done,
                    total_bytes: s.total_bytes,
                    files_done: s.files_done,
                    total_files: s.total_files,
                    seconds_elapsed: s.seconds_elapsed,
                    seconds_remaining: s.seconds_remaining,
                    current_files: s.current_files,
                });
                return;
            }
            Ok(Message::Summary(s)) => {
                out.summary = Some(s);
                return;
            }
            Ok(Message::Error { error, item }) => {
                out.file_errors += 1;
                if out.error_samples.len() < ERROR_SAMPLES {
                    let msg = error.get("message").and_then(|m| m.as_str()).map(str::to_string);
                    out.error_samples.push(match msg {
                        Some(m) if item.is_empty() => m,
                        Some(m) => format!("{item}: {m}"),
                        None => format!("{item}: {error}"),
                    });
                }
                return;
            }
            Ok(Message::Other) => return,
            Err(_) => {} // not restic JSON → treat as text
        }
    }
    if !from_stderr || trimmed.is_empty() {
        return;
    }
    if trimmed.to_ascii_lowercase().contains("retrying") {
        out.retries += 1;
    }
    if out.stderr_tail.len() == STDERR_TAIL {
        out.stderr_tail.remove(0);
    }
    out.stderr_tail.push(trimmed.to_string());
}

#[derive(Debug, thiserror::Error)]
pub enum InitError {
    #[error("a repo already exists at the target")]
    RepoExists,
    #[error("restic init failed: {0}")]
    Other(String),
}

fn last_lines(s: &str, n: usize) -> String {
    let v: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    v[v.len().saturating_sub(n)..].join("\n")
}

/// `rclone listremotes` → names without the colon (empty if rclone fails).
pub async fn list_remotes(rclone: &Path, rclone_config: Option<&Path>) -> Vec<String> {
    try_list_remotes(rclone, rclone_config).await.unwrap_or_default()
}

/// Like [`list_remotes`], but `None` if rclone couldn't be queried.
pub async fn try_list_remotes(rclone: &Path, rclone_config: Option<&Path>) -> Option<Vec<String>> {
    let mut c = Command::new(rclone);
    c.arg("listremotes").stdin(Stdio::null());
    if let Some(rc) = rclone_config {
        c.env("RCLONE_CONFIG", rc);
    }
    match c.output().await {
        Ok(o) if o.status.success() => Some(
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(|l| l.trim().trim_end_matches(':').to_string())
                .filter(|l| !l.is_empty())
                .collect(),
        ),
        Ok(o) => {
            tracing::warn!("rclone listremotes: {}", String::from_utf8_lossy(&o.stderr).trim());
            None
        }
        Err(e) => {
            tracing::warn!("rclone listremotes: {e}");
            None
        }
    }
}

/// Message for when a target's remote is missing from the agent's rclone config.
pub fn missing_remote_message(remote: &str, rclone_config: Option<&Path>) -> String {
    let wo = match rclone_config {
        Some(p) => format!("from {}", p.display()),
        None => "from the default config of the agent user (root)".to_string(),
    };
    format!(
        "rclone remote '{remote}' is missing {wo}. The agent runs as root and can't see other \
         users' rclone.conf: upload rclone.conf in the web UI under Targets (it's distributed to all \
         nodes), or put an rclone.conf next to agent.toml (mode 0600) and \
         run `skytender agent reload`."
    )
}

/// `<prog> version` → first line, e.g. "restic 0.20.0 compiled with go1.25 on darwin/arm64".
pub async fn version(prog: &Path) -> Option<String> {
    let out = Command::new(prog).arg("version").output().await.ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    s.lines().next().map(|l| l.trim().to_string())
}

/// Generates a random repo password (32 bytes, hex) in a new file with mode 0600.
pub fn generate_password_file(path: &Path) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf).map_err(|e| anyhow::anyhow!("random numbers: {e}"))?;
    let hex: String = buf.iter().map(|b| format!("{b:02x}")).collect();
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    writeln!(f, "{hex}")?;
    f.sync_all()?;
    Ok(())
}

/// Create a directory with mode 0700 (if it doesn't exist).
pub fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(lines: &[(&str, bool)]) -> (BackupOutcome, Vec<Progress>) {
        let mut out = BackupOutcome::default();
        let mut prog = Vec::new();
        for (l, err) in lines {
            handle_line(l, &mut out, &mut |p| prog.push(p), *err);
        }
        (out, prog)
    }

    #[test]
    fn parses_restic_json() {
        let (out, prog) = feed(&[
            (r#"{"message_type":"status","seconds_elapsed":5,"seconds_remaining":20,"percent_done":0.2,"total_files":10,"files_done":2,"total_bytes":1000,"bytes_done":200,"current_files":["/a/b"]}"#, false),
            (r#"{"message_type":"error","error":{"message":"open /x: permission denied"},"during":"archival","item":"/x"}"#, true),
            ("Load(<data/1234>, 0, 0) returned error, retrying after 720ms: 502 Bad Gateway", true),
            ("Save(<data/abcd>) returned error, Retrying after 1.2s: EOF", true),
            (r#"{"message_type":"summary","files_new":3,"files_changed":1,"files_unmodified":6,"data_added":4096,"data_added_packed":2048,"total_files_processed":10,"total_bytes_processed":1000,"total_duration":12.5,"snapshot_id":"deadbeef"}"#, false),
            (r#"{"message_type":"verbose_status","action":"new"}"#, false),
        ]);
        assert_eq!(prog.len(), 1);
        assert_eq!(prog[0].current_files, vec!["/a/b"]);
        assert_eq!(out.file_errors, 1);
        assert_eq!(out.error_samples, vec!["/x: open /x: permission denied"]);
        assert_eq!(out.retries, 2);
        let s = out.summary.unwrap();
        assert_eq!((s.files_new, s.data_added_packed, s.snapshot_id.as_deref()), (3, Some(2048), Some("deadbeef")));
    }

    #[test]
    fn error_text_prefers_fatal() {
        let (out, _) = feed(&[
            ("some noise", true),
            ("Fatal: unable to open repository at rclone:x:y: unexpected HTTP response (401)", true),
            ("more noise", true),
        ]);
        assert!(out.error_text().unwrap().starts_with("Fatal: unable"));
    }

    #[test]
    fn ls_one_level_dirs_first() {
        let text = r#"{"struct_type":"snapshot","id":"x"}
{"name":"data","type":"dir","path":"/d/data","mtime":"2026-11-29T18:41:39+01:00","struct_type":"node"}
{"name":"z.txt","type":"file","path":"/d/data/z.txt","size":8,"mtime":"2026-11-29T18:41:39+01:00","struct_type":"node"}
{"name":"sub","type":"dir","path":"/d/data/sub","mtime":"2026-11-29T18:41:39+01:00","struct_type":"node"}"#;
        let v = parse_ls(text, "/d/data");
        assert_eq!(v.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), vec!["sub", "z.txt"]);
        assert_eq!(v[1].size, Some(8));
    }

    #[test]
    fn json_errors_make_readable_text() {
        let run = JsonRun {
            json_errors: vec![
                "pack 7a4d: does not exist".into(),
                "The repository contains damaged pack files.".into(),
                "restic repair packs 7a4d / restic repair snapshots --forget".into(),
                "Fatal: repository contains errors".into(),
            ],
            ..Default::default()
        };
        assert_eq!(
            run.error_text(),
            "pack 7a4d: does not exist · restic repair packs 7a4d / restic repair snapshots --forget · Fatal: repository contains errors"
        );
    }

    #[test]
    fn forget_counts_removed() {
        let t = r#"[{"host":"h","keep":[{}],"remove":[{},{}]},{"host":"h","keep":[{}],"remove":null}]"#;
        assert_eq!(forget_removed(t), 2);
        assert_eq!(forget_removed("garbage"), 0);
    }

    #[test]
    fn password_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sec/x.password");
        generate_password_file(&p).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(p.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::read_to_string(&p).unwrap().trim().len(), 64);
        assert!(generate_password_file(&p).is_err(), "never overwrite");
    }
}
