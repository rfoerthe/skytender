//! restic as a child process: invocation, JSON parsing, exit codes.
//!
//! Secrets never end up on the command line: the password comes via
//! `RESTIC_PASSWORD_FILE` (file 0600), the rclone config via `RCLONE_CONFIG`.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use skytender_proto::status::Progress;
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
    /// restic's final error before it exits (printed on stderr even in `--json` mode).
    ExitError {
        #[serde(default)]
        message: String,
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
    /// Message of restic's final `exit_error` JSON line.
    pub exit_error: Option<String>,
    pub cancelled: bool,
}

impl BackupOutcome {
    /// Short error description: restic's exit error, preceded by the last Fatal/error
    /// lines from stderr. Backend retry notices are skipped – they are not the cause.
    pub fn error_text(&self) -> Option<String> {
        if let Some(t) = self.exit_error.as_deref().and_then(ghost_lock_text) {
            return Some(t);
        }
        let tail: Vec<&str> = self.stderr_tail.iter().map(String::as_str).filter(|l| !is_retry_notice(l)).collect();
        let fatal: Vec<&str> = tail.iter().copied().filter(|l| l.contains("Fatal") || l.contains("error")).collect();
        let keep = if self.exit_error.is_some() { 2 } else { 3 };
        let mut lines: Vec<&str> = if fatal.is_empty() { tail } else { fatal };
        lines.drain(..lines.len().saturating_sub(keep));
        if let Some(e) = self.exit_error.as_deref().filter(|e| !lines.contains(e)) {
            lines.push(e);
        }
        if lines.is_empty() {
            // nothing but retry notices: the last one is still better than nothing
            lines.extend(self.stderr_tail.last().map(String::as_str));
        }
        (!lines.is_empty()).then(|| with_hints(lines.join("\n")))
    }
}

/// restic's notice that a backend call failed and will be repeated
/// ("Load(<data/…>, 0, 0) returned error, retrying after 720ms: …").
fn is_retry_notice(line: &str) -> bool {
    line.to_ascii_lowercase().contains("retrying after")
}

/// restic could not create its lock because the backend lists a lock file that it
/// then cannot load ("unable to create lock in backend: <lock/043e1dffcf> does not
/// exist"). Seen with Internxt, whose folder listing can keep entries whose data is
/// gone; `restic unlock` skips such locks, so the error repeats on every run until
/// the entry disappears from the listing. Returns the error with an explanation.
fn ghost_lock_text(msg: &str) -> Option<String> {
    let msg = msg.trim();
    if !msg.contains("unable to create lock in backend")
        || !(msg.contains("does not exist") || msg.contains("no such file"))
    {
        return None;
    }
    let lock = msg
        .split_once("<lock/")
        .and_then(|(_, rest)| rest.split_once('>'))
        .map_or_else(|| "a lock file".to_string(), |(id, _)| format!("lock file locks/{id}…"));
    Some(format!(
        "{msg} – the storage lists {lock} but cannot read it (its listing is out of sync with \
         its data; seen with Internxt). restic unlock cannot remove such a lock: the error \
         persists until the provider drops the entry or it is deleted from the repo's locks/ folder"
    ))
}

/// restic's message when `rclone serve restic --stdio` stopped answering on its pipe.
const STDIO_CLOSED: &str = "rclone stdio connection already closed";

/// Adds an explanation to restic errors whose cause isn't obvious from the text.
fn with_hints(text: String) -> String {
    if text.contains(STDIO_CLOSED) {
        return format!(
            "{text}\n– rclone ended its connection to restic. This usually comes from an option in \
             the remote's rclone.conf section that makes rclone print to the terminal or wait for \
             input (such as global.progress = true; Skytender switches off global.progress and \
             global.interactive itself) or from rclone crashing: check the remote's section and run \
             `rclone lsd <remote>:` on the node"
        );
    }
    text
}

/// rclone options under which `rclone serve restic --stdio` cannot work: progress output
/// goes to stdout and corrupts the protocol on it, interactive mode waits for an answer.
/// A remote's `global.*` options in rclone.conf beat command-line flags and environment
/// variables, but options in the connection string beat the config file. Appended to the
/// remote's name, with the separating comma.
const STDIO_OVERRIDES: &str = ",global.progress=false,global.interactive=false";

/// The repository with [`STDIO_OVERRIDES`] added to the rclone remote's connection string
/// (`rclone:remote:path` → `rclone:remote,global.progress=false,…:path`). Other
/// repositories, and remotes with quoted parameters, are left as they are.
fn stdio_safe_repository(repository: &str) -> Cow<'_, str> {
    let Some(rest) = repository.strip_prefix("rclone:") else {
        return Cow::Borrowed(repository);
    };
    // an on-the-fly remote (":local:path") starts with its colon
    let start = usize::from(rest.starts_with(':'));
    let Some(end) = rest[start..].find(':').map(|i| i + start) else {
        return Cow::Borrowed(repository);
    };
    let remote = &rest[..end];
    if remote.len() == start || remote.contains(['"', '\'']) {
        return Cow::Borrowed(repository);
    }
    Cow::Owned(format!("rclone:{remote}{STDIO_OVERRIDES}{}", &rest[end..]))
}

/// Removes [`STDIO_OVERRIDES`] from restic's output again, so errors show the
/// repository as it is configured.
fn hide_overrides(text: &str) -> Cow<'_, str> {
    if text.contains(STDIO_OVERRIDES) { Cow::Owned(text.replace(STDIO_OVERRIDES, "")) } else { Cow::Borrowed(text) }
}

const STDERR_TAIL: usize = 30;
const ERROR_SAMPLES: usize = 10;
const STOP_GRACE: Duration = Duration::from_secs(30);

impl Tools {
    fn command(&self, repo: &Repo) -> Command {
        let mut c = Command::new(&self.restic);
        c.arg("-r")
            .arg(stdio_safe_repository(&repo.repository).as_ref())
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
        Ok((out.status.code().unwrap_or(-1), hide_overrides(text.trim()).into_owned()))
    }

    /// Creates a new repo. Fails with `RepoExists` if there's already one there.
    pub async fn init(&self, repo: &Repo) -> Result<(), InitError> {
        let (code, text) = self.simple(repo, &["init"]).await.map_err(|e| InitError::Other(e.to_string()))?;
        match code {
            0 => Ok(()),
            _ if text.contains("already exists") || text.contains("already initialized") => Err(InitError::RepoExists),
            _ => Err(InitError::Other(with_hints(last_lines(&text, 3)))),
        }
    }

    /// Removes stale locks (restic only removes locks of dead/old processes).
    pub async fn unlock(&self, repo: &Repo) -> Result<()> {
        let (code, text) = self.simple(repo, &["unlock"]).await?;
        if code != 0 {
            bail!("restic unlock: {}", with_hints(last_lines(&text, 3)));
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
    /// Message of restic's final `exit_error` line (also in `json_errors`).
    pub exit_error: Option<String>,
    /// Latest backend retry notice; kept out of `json_errors` so it can't crowd out the cause.
    pub last_retry: Option<String>,
    pub cancelled: bool,
}

/// At most this many `error` messages are kept (the `exit_error` always is).
const JSON_ERRORS: usize = 20;

impl JsonRun {
    /// Records a JSON `error`/`exit_error` message (multi-line text joined with " / ").
    pub fn push_json_error(&mut self, is_exit: bool, msg: &str) {
        let msg = msg.split('\n').map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" / ");
        if msg.is_empty() {
            return;
        }
        if is_exit {
            self.exit_error = Some(msg.clone());
        } else if is_retry_notice(&msg) {
            self.last_retry = Some(msg);
            return;
        } else if self.json_errors.len() >= JSON_ERRORS {
            return;
        }
        self.json_errors.push(msg);
    }

    pub fn error_text(&self) -> String {
        if let Some(t) = self.exit_error.as_deref().and_then(ghost_lock_text) {
            return t;
        }
        with_hints(self.raw_error_text())
    }

    fn raw_error_text(&self) -> String {
        if let Some(first) = self.json_errors.first() {
            // first error message, restic's repair hint, final Fatal/exit text
            let mut parts: Vec<&str> = vec![first];
            parts.extend(self.json_errors.iter().map(String::as_str).filter(|m| m.contains("restic repair")));
            if let Some(last) = self
                .json_errors
                .last()
                .filter(|l| l.starts_with("Fatal") || Some(l.as_str()) == self.exit_error.as_deref())
            {
                parts.push(last);
            }
            parts.dedup();
            return parts.join(" · ");
        }
        let tail: Vec<&str> = self.stderr_tail.iter().map(String::as_str).filter(|l| !is_retry_notice(l)).collect();
        let fatal: Vec<&str> = tail.iter().copied().filter(|l| l.contains("Fatal") || l.contains("error")).collect();
        let lines: Vec<&str> = if fatal.is_empty() { tail } else { fatal };
        if lines.is_empty() {
            // nothing but retry notices: the last one is still better than nothing
            return self.last_retry.clone().or_else(|| self.stderr_tail.last().cloned()).unwrap_or_default();
        }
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
            let line = hide_overrides(line);
            let t = line.trim();
            if (t.starts_with('{') || t.starts_with('['))
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(t)
            {
                match v.get("message_type").and_then(|m| m.as_str()) {
                    Some("summary") => out.summary = Some(v.clone()),
                    Some(kind @ ("error" | "exit_error")) => {
                        let msg = v
                            .get("message")
                            .and_then(|m| m.as_str())
                            .or_else(|| v.pointer("/error/message").and_then(|m| m.as_str()))
                            .unwrap_or_default();
                        out.push_json_error(kind == "exit_error", msg);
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
            bail!("restic {}: {}", args.first().unwrap_or(&""), with_hints(last_lines(&hide_overrides(&err), 3)));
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
        .map(|groups| groups.iter().map(|g| g.get("remove").and_then(|r| r.as_array()).map_or(0, |r| r.len())).sum())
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
    let line = hide_overrides(line);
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
            Ok(Message::ExitError { message }) => {
                let message = message.trim();
                if !message.is_empty() {
                    out.exit_error = Some(message.to_string());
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

/// Removes repo caches restic can no longer open and returns their paths.
///
/// restic keeps one cache folder per repo (`<cache_dir>/<repo id>/`) whose `version` file
/// holds a number. If the machine crashes right after restic created a cache, that file can
/// be left empty; every later restic call on that repo then fails with "unable to open
/// cache: readVersion" until the folder is removed. The cache is only a copy of data in the
/// repo, so removing it is safe: restic rebuilds it on the next run.
///
/// Only `version` files older than `min_age` count: a restic process running right now may
/// have just created its cache and not written the number yet. Pass `Duration::ZERO` when
/// no restic can be running (agent start).
pub fn heal_cache_dir(cache_dir: &Path, min_age: Duration) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return vec![];
    };
    let mut removed = vec![];
    for entry in entries.flatten() {
        let dir = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let version = dir.join("version");
        let Ok(meta) = std::fs::metadata(&version) else {
            continue; // no version file: restic writes one itself
        };
        if std::fs::read_to_string(&version).is_ok_and(|v| v.trim().parse::<u32>().is_ok()) {
            continue;
        }
        let old_enough = meta.modified().ok().and_then(|m| m.elapsed().ok()).is_some_and(|age| age >= min_age);
        if !old_enough {
            continue;
        }
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => removed.push(dir),
            Err(e) => tracing::error!(dir = %dir.display(), "removing a broken restic cache: {e}"),
        }
    }
    removed
}

/// [`heal_cache_dir`] with a log line per removed cache.
pub fn heal_cache_dir_logged(cache_dir: &Path, min_age: Duration) {
    for dir in heal_cache_dir(cache_dir, min_age) {
        tracing::warn!(dir = %dir.display(), "Removed a broken restic cache (unreadable version file, e.g. after a crash); restic rebuilds it");
    }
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

/// Creates `dir` and any missing parents like the nearest folder that exists: same owner and
/// group, same permissions except write access for group and others and special bits (so
/// a folder in `/tmp` isn't world-writable). For a restore destination someone picked: as
/// root, a folder in a user's home then belongs to that user. If the owner can't be set
/// (the agent doesn't run as root), the folders keep the agent's user.
pub fn create_dir_like_parent(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let mut missing = vec![];
    let mut existing = dir;
    while !existing.exists() {
        missing.push(existing);
        existing = existing.parent().with_context(|| format!("no existing parent folder for {}", dir.display()))?;
    }
    let like = std::fs::metadata(existing).with_context(|| format!("reading {}", existing.display()))?;
    let mode = like.mode() & 0o755;
    for d in missing.into_iter().rev() {
        match std::fs::create_dir(d) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            r => r.with_context(|| format!("creating {}", d.display()))?,
        }
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("setting permissions of {}", d.display()))?;
        if let Err(e) = std::os::unix::fs::chown(d, Some(like.uid()), Some(like.gid())) {
            tracing::debug!(dir = %d.display(), "keeping the agent's owner: {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_destination_is_created_like_its_parent() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let dest = home.join("restore2/nested");
        create_dir_like_parent(&dest).unwrap();
        for p in [home.join("restore2"), dest.clone()] {
            let m = std::fs::metadata(&p).unwrap();
            assert_eq!(m.mode() & 0o7777, 0o755, "{}: no sticky bit, not writable for others", p.display());
            assert_eq!(m.uid(), std::fs::metadata(&home).unwrap().uid());
        }
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        create_dir_like_parent(&home.join("private")).unwrap();
        assert_eq!(std::fs::metadata(home.join("private")).unwrap().mode() & 0o7777, 0o700);
        create_dir_like_parent(&dest).unwrap(); // exists: nothing to do
    }

    #[test]
    fn broken_cache_is_removed_once_old_enough() {
        let d = tempfile::tempdir().unwrap();
        let cache = d.path();
        let mk = |name: &str, version: Option<&str>| {
            let dir = cache.join(name);
            std::fs::create_dir_all(dir.join("index")).unwrap();
            if let Some(v) = version {
                std::fs::write(dir.join("version"), v).unwrap();
            }
            dir
        };
        let ok = mk("ok", Some("2"));
        let ok_newline = mk("ok_newline", Some("1\n"));
        let empty = mk("empty", Some(""));
        let garbage = mk("garbage", Some("\0\0"));
        let no_version = mk("no_version", None);
        std::fs::write(cache.join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55").unwrap();

        // Just written: may belong to a restic that is still starting up.
        assert!(heal_cache_dir(cache, Duration::from_secs(3600)).is_empty());
        assert!(empty.exists());

        let mut removed = heal_cache_dir(cache, Duration::ZERO);
        removed.sort();
        assert_eq!(removed, vec![empty.clone(), garbage.clone()]);
        assert!(!empty.exists() && !garbage.exists());
        assert!(ok.exists() && ok_newline.exists() && no_version.exists());
        assert!(cache.join("CACHEDIR.TAG").exists());

        assert!(heal_cache_dir(&cache.join("missing"), Duration::ZERO).is_empty());
    }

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
            (
                r#"{"message_type":"status","seconds_elapsed":5,"seconds_remaining":20,"percent_done":0.2,"total_files":10,"files_done":2,"total_bytes":1000,"bytes_done":200,"current_files":["/a/b"]}"#,
                false,
            ),
            (
                r#"{"message_type":"error","error":{"message":"open /x: permission denied"},"during":"archival","item":"/x"}"#,
                true,
            ),
            ("Load(<data/1234>, 0, 0) returned error, retrying after 720ms: 502 Bad Gateway", true),
            ("Save(<data/abcd>) returned error, Retrying after 1.2s: EOF", true),
            (
                r#"{"message_type":"summary","files_new":3,"files_changed":1,"files_unmodified":6,"data_added":4096,"data_added_packed":2048,"total_files_processed":10,"total_bytes_processed":1000,"total_duration":12.5,"snapshot_id":"deadbeef"}"#,
                false,
            ),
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

    // Captured from restic 0.20 against an Internxt repo whose listing kept a lock
    // file that could no longer be loaded.
    const GHOST_EXIT: &str = r#"{"message_type":"exit_error","code":1,"message":"unable to create lock in backend: <lock/043e1dffcf> does not exist"}"#;

    #[test]
    fn backup_error_text_uses_exit_error_not_retries() {
        let (out, _) = feed(&[
            (
                "Load(<lock/a67649e40f>, 0, 0) returned error, retrying after 5.489507548s: <lock/a67649e40f> does not exist",
                true,
            ),
            (
                "Load(<lock/043e1dffcf>, 0, 0) returned error, retrying after 4.708441471s: <lock/043e1dffcf> does not exist",
                true,
            ),
            ("Load(<lock/043e1dffcf>, 0, 0) failed: <lock/043e1dffcf> does not exist", true),
            (GHOST_EXIT, true),
        ]);
        assert_eq!(out.retries, 2);
        assert_eq!(out.file_errors, 0);
        let text = out.error_text().unwrap();
        assert!(text.starts_with("unable to create lock in backend: <lock/043e1dffcf> does not exist – "), "{text}");
        assert!(text.contains("locks/043e1dffcf…") && text.contains("restic unlock cannot remove"), "{text}");
        assert!(!text.contains("retrying"), "{text}");

        let (out, _) = feed(&[
            ("Save(<data/abcd>) returned error, retrying after 1.2s: EOF", true),
            (r#"{"message_type":"exit_error","code":1,"message":"unable to save snapshot: EOF"}"#, true),
        ]);
        assert_eq!(out.error_text().unwrap(), "unable to save snapshot: EOF");

        // only retry notices: still say something
        let (out, _) = feed(&[("Save(<data/abcd>) returned error, retrying after 1.2s: EOF", true)]);
        assert!(out.error_text().unwrap().contains("retrying"));
    }

    #[test]
    fn check_error_text_explains_ghost_lock() {
        let mut run = JsonRun { exit_code: Some(1), ..Default::default() };
        for i in 0..64 {
            run.push_json_error(false, &format!("Load(<lock/043e1dffcf>, 0, 0) returned error, retrying after {i}ms: <lock/043e1dffcf> does not exist"));
        }
        for _ in 0..12 {
            run.push_json_error(false, "Load(<lock/043e1dffcf>, 0, 0) failed: <lock/043e1dffcf> does not exist");
        }
        let v: serde_json::Value = serde_json::from_str(GHOST_EXIT).unwrap();
        run.push_json_error(true, v["message"].as_str().unwrap());
        assert_eq!(
            run.exit_error.as_deref(),
            Some("unable to create lock in backend: <lock/043e1dffcf> does not exist")
        );
        let text = run.error_text();
        assert!(
            text.starts_with("unable to create lock in backend: <lock/043e1dffcf> does not exist – the storage lists"),
            "{text}"
        );

        // local backend wording, unknown lock id
        assert!(
            ghost_lock_text("unable to create lock in backend: open /r/locks/x: no such file or directory")
                .unwrap()
                .contains("a lock file")
        );
        assert!(ghost_lock_text("unable to create lock in backend: 401 Unauthorized").is_none());
    }

    #[test]
    fn check_error_text_skips_retries_and_keeps_exit_error() {
        let mut run = JsonRun { exit_code: Some(1), ..Default::default() };
        for _ in 0..30 {
            run.push_json_error(false, "Load(<data/7a4d>, 0, 0) returned error, retrying after 1s: 502 Bad Gateway");
        }
        run.push_json_error(false, "pack 7a4d: does not exist");
        for i in 0..30 {
            run.push_json_error(false, &format!("pack {i}: does not exist"));
        }
        run.push_json_error(true, "repository contains errors");
        assert_eq!(run.json_errors.len(), JSON_ERRORS + 1);
        assert_eq!(run.error_text(), "pack 7a4d: does not exist · repository contains errors");

        let mut only_retries = JsonRun { exit_code: Some(1), ..Default::default() };
        only_retries
            .push_json_error(false, "Load(<data/7a4d>, 0, 0) returned error, retrying after 1s: 502 Bad Gateway");
        assert!(only_retries.error_text().contains("502 Bad Gateway"));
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

    #[test]
    fn rclone_repository_gets_stdio_overrides() {
        let o = ",global.progress=false,global.interactive=false";
        assert_eq!(stdio_safe_repository("rclone:filen:restic/odin"), format!("rclone:filen{o}:restic/odin"));
        assert_eq!(stdio_safe_repository("rclone:kd,vendor=other:a/b"), format!("rclone:kd,vendor=other{o}:a/b"));
        assert_eq!(stdio_safe_repository("rclone::local:/srv/repo"), format!("rclone::local{o}:/srv/repo"));
        assert_eq!(stdio_safe_repository("rclone:x:"), format!("rclone:x{o}:"));
        // left alone: other backends, no remote, quoted parameters
        for r in ["/srv/repo", "s3:host/bucket", "rclone:nocolon", "rclone::nopath", "rclone:k,p=\"a:b\":c"] {
            assert_eq!(stdio_safe_repository(r), r);
        }
        // restic's messages show the repository as configured
        let msg = format!("Fatal: unable to open repository at rclone:filen{o}:restic/odin: boom");
        assert_eq!(hide_overrides(&msg), "Fatal: unable to open repository at rclone:filen:restic/odin: boom");
        let (out, _) = feed(&[(&msg, true)]);
        assert_eq!(out.error_text().unwrap(), "Fatal: unable to open repository at rclone:filen:restic/odin: boom");
    }

    #[test]
    fn closed_rclone_connection_points_at_the_config() {
        let (out, _) = feed(&[
            ("Load(<config/0000000000>, 0, 0) failed: rclone stdio connection already closed", true),
            ("Fatal: circuit breaker open for file <key/1d7b>", true),
            (
                r#"{"message_type":"exit_error","code":1,"message":"unable to create lock in backend: rclone stdio connection already closed"}"#,
                true,
            ),
        ]);
        let text = out.error_text().unwrap();
        assert!(
            text.starts_with(
                "Fatal: circuit breaker open for file <key/1d7b>\nunable to create lock in backend: rclone stdio \
                 connection already closed\n– rclone ended its connection"
            ),
            "{text}"
        );
        assert!(text.contains("global.progress = true"), "{text}");

        let mut run = JsonRun::default();
        run.push_json_error(true, "unable to create lock in backend: rclone stdio connection already closed");
        assert!(run.error_text().contains("rclone.conf section"), "{}", run.error_text());

        // other errors stay as they are
        let mut run = JsonRun::default();
        run.push_json_error(true, "repository contains errors");
        assert_eq!(run.error_text(), "repository contains errors");
    }

    fn on_path(name: &str) -> Option<PathBuf> {
        std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
    }

    /// End to end with the real restic and rclone (skipped when they're missing): a
    /// remote with `global.progress = true` (and `global.interactive = true`) in its
    /// rclone.conf section used to break every restic call against it.
    #[tokio::test]
    async fn backup_works_despite_remote_global_progress() {
        let (Some(restic), Some(rclone)) = (on_path("restic"), on_path("rclone")) else {
            eprintln!("restic or rclone not on PATH – skipping");
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let conf = d.path().join("rclone.conf");
        std::fs::write(&conf, "[loc]\ntype = local\nglobal.progress = true\nglobal.interactive = true\n").unwrap();
        let src = d.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.txt"), "hello").unwrap();
        let tools = Tools { restic, rclone, rclone_config: Some(conf), cache_dir: d.path().join("cache") };
        let repo = Repo {
            repository: format!("rclone:loc:{}/repo", d.path().display()),
            password_file: d.path().join("sec/repo.password"),
            connections: 2,
        };
        generate_password_file(&repo.password_file).unwrap();

        let run = async {
            tools.init(&repo).await.expect("restic init");
            let (_tx, cancel) = watch::channel(false);
            let req =
                BackupRequest { paths: vec![src.display().to_string()], host: "test".into(), ..Default::default() };
            let out = tools.backup(&repo, &req, |_| {}, cancel).await.unwrap();
            assert_eq!(out.exit_code, Some(0), "{:?}", out.error_text());
            assert!(out.summary.and_then(|s| s.snapshot_id).is_some());
            assert_eq!(tools.snapshots(&repo).await.unwrap().len(), 1);
        };
        tokio::time::timeout(Duration::from_secs(120), run).await.expect("restic hung");
    }
}
