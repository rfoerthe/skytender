//! restic as a child process: invocation, JSON parsing, exit codes.
//!
//! Secrets never end up on the command line: the password comes via
//! `RESTIC_PASSWORD_FILE` (file 0600), the rclone config via `RCLONE_CONFIG`.
//!
//! restic reaches an `rclone:` repository in one of two ways ([`RcloneTransport`]):
//! by default the agent runs `rclone serve restic` on a private Unix socket for each
//! restic call and points restic at `rest:http+unix://<socket>:/`; alternatively restic
//! starts `rclone serve restic --stdio` itself. Both open the same repository.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
pub use skytender_proto::config::RcloneTransport;
use skytender_proto::config::{DEFAULT_PACK_SIZE_MIB, default_read_concurrency};
use skytender_proto::status::{Progress, Transfer};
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
    #[serde(default)]
    pub rclone_transport: RcloneTransport,
    /// `--read-concurrency` for backups.
    #[serde(default = "default_read_concurrency")]
    pub read_concurrency: u32,
    /// Private directory for the rclone sockets (socket transport); `None`: the stdio transport.
    #[serde(default)]
    pub socket_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, serde::Serialize, Deserialize)]
pub struct Repo {
    pub repository: String,
    pub password_file: PathBuf,
    pub connections: u32,
    /// `--pack-size` for commands that write pack files (backup, prune).
    pub pack_size_mib: u32,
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

/// Longest socket path that fits `sun_path` (104 bytes on macOS, 108 on Linux, with the NUL).
const MAX_SOCKET_PATH: usize = 100;
/// How long `rclone serve restic` may take to open its socket (logging in to the remote included).
const RCLONE_START_TIMEOUT: Duration = Duration::from_secs(60);
const RCLONE_STDERR_TAIL: usize = 20;
/// File name prefix of the agent's rclone sockets.
const SOCKET_PREFIX: &str = "rclone-";

/// The repository restic is pointed at for one call. With the socket transport it owns the
/// `rclone serve restic` behind the socket, which stops when this is dropped: keep it alive
/// until restic has exited.
pub(crate) struct Backend {
    /// The `-r` argument.
    url: String,
    /// The repository as configured, shown in messages instead of `url`.
    repository: String,
    server: Option<RcloneServer>,
}

impl Backend {
    /// `text` with the socket URL replaced by the configured repository, and without the
    /// rclone overrides ([`STDIO_OVERRIDES`]).
    fn tidy(&self, text: &str) -> String {
        let text = if self.url == self.repository {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(text.replace(&self.url, &self.repository))
        };
        hide_overrides(&text).into_owned()
    }

    /// rclone's own error lines (socket transport), to add to a failed restic run's messages.
    fn rclone_errors(&self) -> Vec<String> {
        let Some(server) = &self.server else { return vec![] };
        let tail = server.stderr.lock().unwrap_or_else(|e| e.into_inner());
        tail.iter()
            .filter(|l| l.contains("ERROR") || l.contains("CRITICAL") || l.contains("Failed"))
            .map(|l| format!("rclone error: {}", strip_rclone_log_prefix(l)))
            .collect()
    }
}

/// `2026/12/19 17:00:00 ERROR : message` → `ERROR : message`.
fn strip_rclone_log_prefix(line: &str) -> &str {
    let mut parts = line.splitn(3, ' ');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(d), Some(t), Some(rest)) if d.contains('/') && t.contains(':') => rest,
        _ => line,
    }
}

/// How often rclone reports its transfer statistics during a backup.
const RCLONE_STATS_INTERVAL: &str = "2s";
/// The current speed is the average over this many seconds: pack files go out in bursts.
const SPEED_WINDOW_SECS: f64 = 10.0;
/// restic puts this before every line of the rclone it started (stdio transport).
const RCLONE_LINE: &str = "rclone: ";

/// Makes rclone log its transfer statistics as JSON lines (see [`TransferMeter::rclone_line`]).
/// As environment variables, they also reach the rclone that restic starts (stdio transport).
fn report_transfers(cmd: &mut Command) {
    cmd.env("RCLONE_USE_JSON_LOG", "true")
        .env("RCLONE_STATS", RCLONE_STATS_INTERVAL)
        .env("RCLONE_STATS_LOG_LEVEL", "NOTICE");
}

/// Transfer speed of one restic run, from rclone's statistics.
#[derive(Debug, Default)]
struct TransferMeter {
    /// (seconds since rclone started, bytes transferred); the last [`SPEED_WINDOW_SECS`].
    samples: VecDeque<(f64, u64)>,
}

impl TransferMeter {
    fn add(&mut self, elapsed: f64, bytes: u64) {
        if self.samples.back().is_some_and(|(t, _)| elapsed <= *t) {
            self.samples.clear(); // a new rclone process
        }
        self.samples.push_back((elapsed, bytes));
        // keep one sample at or before the start of the window
        while self.samples.len() > 2 && elapsed - self.samples[1].0 >= SPEED_WINDOW_SECS {
            self.samples.pop_front();
        }
    }

    /// `None` until rclone has reported something.
    fn transfer(&self) -> Option<Transfer> {
        let mbit = |bytes: u64, secs: f64| if secs > 0.0 { bytes as f64 * 8.0 / secs / 1e6 } else { 0.0 };
        let (now, bytes) = *self.samples.back()?;
        let (from, before) = if self.samples.len() > 1 { self.samples[0] } else { (0.0, 0) };
        Some(Transfer {
            bytes,
            current_mbit_s: mbit(bytes.saturating_sub(before), now - from),
            average_mbit_s: mbit(bytes, now),
        })
    }

    /// Reads a line of rclone's log. Statistics are counted and swallowed (`None`); other
    /// JSON messages come back as in rclone's text log (`ERROR : object: message`), and
    /// anything else as it is.
    fn rclone_line(&mut self, line: &str) -> Option<String> {
        let parsed = line.starts_with('{').then(|| serde_json::from_str::<serde_json::Value>(line).ok()).flatten();
        let Some(v) = parsed else { return Some(line.to_string()) };
        if let Some(stats) = v.get("stats") {
            if let (Some(t), Some(b)) =
                (stats.get("elapsedTime").and_then(|x| x.as_f64()), stats.get("bytes").and_then(|x| x.as_u64()))
            {
                self.add(t, b);
            }
            return None;
        }
        let text = |key| v.get(key).and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty());
        let Some(msg) = text("msg") else { return Some(line.to_string()) };
        let level = text("level").unwrap_or("notice").to_uppercase();
        Some(match text("object") {
            Some(object) => format!("{level} : {object}: {msg}"),
            None => format!("{level} : {msg}"),
        })
    }
}

type SharedMeter = Arc<Mutex<TransferMeter>>;

/// `rclone serve restic` on a Unix socket in a private directory.
struct RcloneServer {
    child: tokio::process::Child,
    socket: PathBuf,
    /// Last lines of rclone's log (stderr).
    stderr: Arc<Mutex<VecDeque<String>>>,
}

impl Drop for RcloneServer {
    fn drop(&mut self) {
        // restic has exited (or never started): nothing is in flight that still matters.
        let _ = self.child.start_kill();
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// The rclone path of an `rclone:` repository (`rclone:pcloud:restic/n1` → `pcloud:restic/n1`).
fn rclone_path(repository: &str) -> Option<&str> {
    repository.strip_prefix("rclone:").filter(|p| !p.is_empty())
}

/// Removes sockets left behind by an agent that was killed (none of its rclone servers run any more).
pub fn remove_stale_sockets(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(SOCKET_PREFIX) && name.ends_with(".sock") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

impl Tools {
    /// Starts `rclone serve restic <path>` on a new socket in `dir` and waits until it accepts connections.
    /// With a `meter`, rclone's transfer statistics go there.
    async fn start_rclone_server(&self, dir: &Path, path: &str, meter: Option<&SharedMeter>) -> Result<RcloneServer> {
        create_private_dir(dir)?;
        let mut id = [0u8; 8];
        getrandom::fill(&mut id).map_err(|e| anyhow::anyhow!("random numbers: {e}"))?;
        let id: String = id.iter().map(|b| format!("{b:02x}")).collect();
        let socket = dir.join(format!("{SOCKET_PREFIX}{id}.sock"));
        if socket.as_os_str().len() > MAX_SOCKET_PATH {
            bail!("socket path {} is too long for a Unix socket", socket.display());
        }
        let mut c = Command::new(&self.rclone);
        c.arg("serve")
            .arg("restic")
            .arg(path)
            .arg("--addr")
            .arg(format!("unix://{}", socket.display()))
            // as restic passes it to its own rclone (stdio transport)
            .arg("--b2-hard-delete")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(rc) = &self.rclone_config {
            c.env("RCLONE_CONFIG", rc);
        }
        if meter.is_some() {
            report_transfers(&mut c);
        }
        let mut child = c.spawn().with_context(|| format!("starting {}", self.rclone.display()))?;
        let stderr: Arc<Mutex<VecDeque<String>>> = Default::default();
        if let Some(err) = child.stderr.take() {
            let tail = stderr.clone();
            let meter = meter.cloned();
            tokio::spawn(async move {
                let mut lines = BufReader::new(err).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let l = match &meter {
                        Some(m) => m.lock().unwrap_or_else(|e| e.into_inner()).rclone_line(&l),
                        None => Some(l),
                    };
                    let Some(l) = l else { continue };
                    let mut t = tail.lock().unwrap_or_else(|e| e.into_inner());
                    if t.len() == RCLONE_STDERR_TAIL {
                        t.pop_front();
                    }
                    t.push_back(l);
                }
            });
        }
        let mut server = RcloneServer { child, socket, stderr };
        let deadline = tokio::time::Instant::now() + RCLONE_START_TIMEOUT;
        loop {
            if tokio::net::UnixStream::connect(&server.socket).await.is_ok() {
                return Ok(server);
            }
            if let Some(status) = server.child.try_wait()? {
                // give the stderr reader a moment to catch rclone's last words
                tokio::time::sleep(Duration::from_millis(100)).await;
                let tail = server.stderr.lock().unwrap_or_else(|e| e.into_inner());
                let why: Vec<&str> = tail.iter().map(|l| strip_rclone_log_prefix(l)).collect();
                bail!("rclone serve restic {path} stopped ({status}): {}", last_lines(&why.join("\n"), 3));
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("rclone serve restic {path} did not start within {} s", RCLONE_START_TIMEOUT.as_secs());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The restic command for `repo`, and the backend that must outlive it.
    async fn command(&self, repo: &Repo) -> Result<(Command, Backend)> {
        self.metered_command(repo, None).await
    }

    /// Like [`Tools::command`]; with a `meter`, rclone reports its transfer statistics. The
    /// rclone server's go to the `meter` directly; an rclone started by restic writes them to
    /// restic's stderr, where the caller has to pick them up.
    async fn metered_command(&self, repo: &Repo, meter: Option<&SharedMeter>) -> Result<(Command, Backend)> {
        let mut backend = Backend { url: repo.repository.clone(), repository: repo.repository.clone(), server: None };
        let mut c = Command::new(&self.restic);
        let safe = stdio_safe_repository(&repo.repository);
        match (self.rclone_transport, &self.socket_dir, rclone_path(&safe)) {
            (RcloneTransport::Socket, Some(dir), Some(path)) => {
                let server = self.start_rclone_server(dir, path, meter).await?;
                backend.url = format!("rest:http+unix://{}:/", server.socket.display());
                backend.server = Some(server);
                c.arg("-r").arg(&backend.url).arg("-o").arg(format!("rest.connections={}", repo.connections));
            }
            _ => {
                c.arg("-r")
                    .arg(safe.as_ref())
                    .arg("-o")
                    .arg(format!("rclone.program={}", self.rclone.display()))
                    .arg("-o")
                    .arg(format!("rclone.connections={}", repo.connections));
                if meter.is_some() {
                    report_transfers(&mut c);
                }
            }
        }
        if repo.pack_size_mib != DEFAULT_PACK_SIZE_MIB {
            c.arg("--pack-size").arg(repo.pack_size_mib.to_string());
        }
        c.arg("--cache-dir")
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
        Ok((c, backend))
    }

    /// Short restic call without progress (init, unlock …).
    async fn simple(&self, repo: &Repo, args: &[&str]) -> Result<(i32, String)> {
        let (mut cmd, backend) = self.command(repo).await?;
        let out = cmd.args(args).output().await.with_context(|| format!("starting {}", self.restic.display()))?;
        let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stdout));
        if !out.status.success() {
            for l in backend.rclone_errors() {
                text.push('\n');
                text.push_str(&l);
            }
        }
        Ok((out.status.code().unwrap_or(-1), backend.tidy(text.trim())))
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
        let meter = SharedMeter::default();
        let (mut cmd, backend) = self.metered_command(repo, Some(&meter)).await?;
        let mut on_progress = |mut p: Progress| {
            p.transfer = meter.lock().unwrap_or_else(|e| e.into_inner()).transfer();
            on_progress(p);
        };
        cmd.arg("backup").arg("--json").arg("--host").arg(&req.host);
        cmd.arg("--read-concurrency").arg(self.read_concurrency.to_string());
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
        let _awake = pid.and_then(crate::platform::keep_awake);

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
                    Ok(Some(l)) => {
                        let l = match l.strip_prefix(RCLONE_LINE) {
                            Some(r) => meter
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .rclone_line(r)
                                .map(|r| format!("{RCLONE_LINE}{r}")),
                            None => Some(l),
                        };
                        if let Some(l) = l {
                            handle_line(&l, &mut out, &mut on_progress, true);
                        }
                    }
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
        if !matches!(out.exit_code, Some(exit::OK | exit::INCOMPLETE)) && !out.cancelled {
            for l in backend.rclone_errors() {
                push_tail(&mut out.stderr_tail, l);
            }
        }
        out.tidy(&backend);
        Ok(out)
    }
}

fn push_tail(tail: &mut Vec<String>, line: String) {
    if tail.len() == STDERR_TAIL {
        tail.remove(0);
    }
    tail.push(line);
}

impl BackupOutcome {
    fn tidy(&mut self, b: &Backend) {
        for l in self.stderr_tail.iter_mut().chain(self.error_samples.iter_mut()).chain(self.exit_error.iter_mut()) {
            *l = b.tidy(l);
        }
    }
}

impl JsonRun {
    fn tidy(&mut self, b: &Backend) {
        for l in self
            .stderr_tail
            .iter_mut()
            .chain(self.json_errors.iter_mut())
            .chain(self.exit_error.iter_mut())
            .chain(self.last_retry.iter_mut())
        {
            *l = b.tidy(l);
        }
    }
}

/// A `[0:05] 50.00%  8 / 16 files deleted` progress line of restic's text output: done,
/// total, and what is counted.
pub fn parse_count(line: &str) -> Option<(u64, u64, &str)> {
    let (_, rest) = line.trim().strip_prefix('[')?.split_once("] ")?;
    let (_, rest) = rest.split_once('%')?;
    let (done, rest) = rest.trim().split_once(" / ")?;
    let (total, what) = rest.split_once(' ')?;
    Some((done.trim().parse().ok()?, total.parse().ok()?, what.trim()))
}

/// What `restic prune` (text output) is doing, from one of its lines.
pub fn prune_step(line: &str) -> Option<&'static str> {
    let what = match parse_count(line) {
        Some((_, _, what)) => what,
        None => line.trim(),
    };
    const STEPS: [(&str, &str); 13] = [
        ("loading", "loading the index"),
        ("finding data", "finding data still in use"),
        ("snapshots", "finding data still in use"),
        ("collecting packs", "sorting out data files"),
        ("packs processed", "sorting out data files"),
        ("repacking", "repacking data files"),
        ("packs repacked", "repacking data files"),
        ("rebuilding index", "updating the index"),
        ("indexes processed", "updating the index"),
        ("old indexes deleted", "updating the index"),
        // packs no index knows, e.g. from a cancelled backup
        ("deleting unreferenced packs", "deleting data files"),
        ("removing", "deleting data files"),
        ("files deleted", "deleting data files"),
    ];
    STEPS.iter().find(|(start, _)| what.starts_with(start)).map(|(_, step)| *step)
}

/// Bytes freed, from the `total prune:  47 blobs / 60.008 MiB` line of `restic prune`.
pub fn prune_freed(line: &str) -> Option<u64> {
    let (_, size) = line.trim().strip_prefix("total prune:")?.split_once(" / ")?;
    let (value, unit) = size.trim().split_once(' ')?;
    let exp = ["B", "KiB", "MiB", "GiB", "TiB"].iter().position(|u| *u == unit)?;
    Some((value.parse::<f64>().ok()? * 1024f64.powi(exp as i32)).round() as u64)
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

/// A line of restic's output.
enum Output<'a> {
    Json(&'a serde_json::Value),
    /// stdout only
    Text(&'a str),
}

impl Tools {
    /// Runs restic with `args` (+ `--json`), passes every JSON line to `on_json`
    /// and aborts on `cancel` via SIGINT (SIGKILL after 30 s).
    pub async fn run_json<F>(
        &self,
        repo: &Repo,
        args: &[String],
        mut on_json: F,
        cancel: watch::Receiver<bool>,
    ) -> Result<JsonRun>
    where
        F: FnMut(&serde_json::Value) + Send,
    {
        let on_output = |o: Output<'_>| {
            if let Output::Json(v) = o {
                on_json(v);
            }
        };
        self.run(repo, args, true, on_output, cancel).await
    }

    /// Like [`Tools::run_json`], but with restic's text output: `on_line` gets every line of
    /// stdout. `forget` and `prune` report no progress with `--json`, only as text (see
    /// [`parse_count`]).
    pub async fn run_text<F>(
        &self,
        repo: &Repo,
        args: &[String],
        mut on_line: F,
        cancel: watch::Receiver<bool>,
    ) -> Result<JsonRun>
    where
        F: FnMut(&str) + Send,
    {
        let on_output = |o: Output<'_>| {
            if let Output::Text(l) = o {
                on_line(l);
            }
        };
        self.run(repo, args, false, on_output, cancel).await
    }

    async fn run<F>(
        &self,
        repo: &Repo,
        args: &[String],
        json: bool,
        mut on_output: F,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<JsonRun>
    where
        F: FnMut(Output<'_>) + Send,
    {
        let (mut cmd, backend) = self.command(repo).await?;
        cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        if json {
            cmd.arg("--json");
        }
        let mut child = cmd.spawn().with_context(|| format!("starting {}", self.restic.display()))?;
        let pid = child.id();
        let _awake = pid.and_then(crate::platform::keep_awake);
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
                on_output(Output::Json(&v));
                return;
            }
            if !is_err {
                on_output(Output::Text(t));
            } else if !t.is_empty() {
                // text output has no `exit_error` line; the lock error comes without "Fatal:"
                if !json && (t.starts_with("Fatal: ") || t.starts_with("unable to create lock")) {
                    out.exit_error = Some(t.to_string());
                }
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
        if out.exit_code != Some(exit::OK) && !out.cancelled {
            for l in backend.rclone_errors() {
                push_tail(&mut out.stderr_tail, l);
            }
        }
        out.tidy(&backend);
        Ok(out)
    }

    /// Short restic call with JSON on stdout (`--no-lock` for read-only access).
    async fn query_json(&self, repo: &Repo, args: &[&str]) -> Result<String> {
        let (mut cmd, backend) = self.command(repo).await?;
        let out = cmd
            .args(args)
            .arg("--json")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .with_context(|| format!("starting {}", self.restic.display()))?;
        if !out.status.success() {
            let mut err = String::from_utf8_lossy(&out.stderr).into_owned();
            for l in backend.rclone_errors() {
                err.push('\n');
                err.push_str(&l);
            }
            bail!("restic {}: {}", args.first().unwrap_or(&""), with_hints(backend.tidy(&last_lines(&err, 3))));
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

    /// What deleting the plan's snapshots would free. A dry run without a lock: nothing changes,
    /// and restic reads only the index and the trees of the snapshots that stay.
    pub async fn reclaimable(&self, repo: &Repo, plan: &str) -> Result<skytender_proto::api::Reclaimable> {
        let ids = plan_snapshots(&self.snapshots(repo).await?, plan, chrono::DateTime::<chrono::Utc>::MAX_UTC);
        if ids.is_empty() {
            return Ok(Default::default());
        }
        let mut args = vec!["--no-lock", "forget", "--prune", "--dry-run"];
        args.extend(ids.iter().map(String::as_str));
        let text = self.query_json(repo, &args).await?;
        let summary = text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .rfind(|v| v.get("message_type").and_then(|m| m.as_str()) == Some("summary"));
        let bytes = |key| summary.as_ref().and_then(|s| s.pointer(key)).and_then(|v| v.as_u64());
        Ok(skytender_proto::api::Reclaimable {
            snapshots: ids.len(),
            freed: bytes("/bytes/remove_total"),
            remaining: bytes("/bytes/remaining"),
        })
    }

    /// One directory level of a snapshot.
    pub async fn ls(&self, repo: &Repo, snapshot: &str, path: &str) -> Result<Vec<skytender_proto::api::LsEntry>> {
        if !path.starts_with('/') {
            bail!("path must be absolute");
        }
        // Given a full ID, restic tries to load a deleted snapshot for half a minute; a prefix it
        // looks up in the list of snapshots first. 16 digits are still unique.
        let id = snapshot.get(..16).unwrap_or(snapshot);
        let text = self.query_json(repo, &["--no-lock", "ls", id, path]).await?;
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

/// IDs of the plan's snapshots taken up to `until`.
pub fn plan_snapshots(
    all: &[skytender_proto::api::SnapshotInfo],
    plan: &str,
    until: chrono::DateTime<chrono::Utc>,
) -> Vec<String> {
    all.iter().filter(|s| s.plan() == Some(plan) && s.time <= until).map(|s| s.id.clone()).collect()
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
                    ..Default::default()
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
    fn transfer_meter_measures_current_and_average_speed() {
        let mut m = TransferMeter::default();
        assert_eq!(m.transfer(), None);
        // captured from rclone 1.76, shortened
        let stats = |t: f64, b: u64| {
            format!(
                r#"{{"level":"notice","msg":"\nTransferred: …","stats":{{"bytes":{b},"elapsedTime":{t},"speed":1.5}},"source":"accounting/stats.go:554"}}"#
            )
        };
        assert_eq!(m.rclone_line(&stats(2.0, 1_000_000)), None);
        let t = m.transfer().unwrap();
        assert_eq!((t.bytes, t.current_mbit_s, t.average_mbit_s), (1_000_000, 4.0, 4.0));
        // 1 MB every 2 s until 20 s, then nothing for 10 s
        for i in 2..=10 {
            m.rclone_line(&stats(2.0 * i as f64, i * 1_000_000));
        }
        let t = m.transfer().unwrap();
        assert_eq!((t.current_mbit_s, t.average_mbit_s), (4.0, 4.0));
        for i in 11..=15 {
            m.rclone_line(&stats(2.0 * i as f64, 10_000_000));
        }
        let t = m.transfer().unwrap();
        assert_eq!((t.bytes, t.current_mbit_s), (10_000_000, 0.0));
        assert!((t.average_mbit_s - 80.0 / 30.0).abs() < 1e-9);
        assert!(m.samples.len() <= 6, "only the window is kept: {}", m.samples.len());
        // a new rclone starts counting again
        m.rclone_line(&stats(1.0, 500_000));
        assert_eq!(m.transfer().unwrap().current_mbit_s, 4.0);
    }

    #[test]
    fn rclone_json_messages_read_like_its_text_log() {
        let mut m = TransferMeter::default();
        let l = r#"{"time":"2026-12-20T18:42:02.95+01:00","level":"critical","msg":"Failed to create file system for \"zz:foo\": didn't find section in config file (\"zz\")","source":"cmd/cmd.go:102"}"#;
        assert_eq!(
            m.rclone_line(l).unwrap(),
            r#"CRITICAL : Failed to create file system for "zz:foo": didn't find section in config file ("zz")"#
        );
        let l = r#"{"level":"error","msg":"Post request put error: 502","object":"data/ab","source":"x"}"#;
        assert_eq!(m.rclone_line(l).unwrap(), "ERROR : data/ab: Post request put error: 502");
        assert_eq!(m.rclone_line("plain text").unwrap(), "plain text");
        assert_eq!(m.rclone_line("{broken").unwrap(), "{broken");
        assert_eq!(m.transfer(), None);
    }

    #[test]
    fn reads_prune_progress() {
        assert_eq!(parse_count("[0:05] 50.00%  8 / 16 files deleted"), Some((8, 16, "files deleted")));
        assert_eq!(parse_count("[1:02:03] 100.00%  4 / 4 old indexes deleted"), Some((4, 4, "old indexes deleted")));
        for l in ["", "loading all snapshots...", "[0:05] 12 snapshots", "removing 16 old packs", "done"] {
            assert_eq!(parse_count(l), None, "{l}");
        }
        for (line, step) in [
            ("loading indexes...", "loading the index"),
            ("finding data that is still in use for 1 snapshots", "finding data still in use"),
            ("[0:00] 100.00%  1 / 1 snapshots", "finding data still in use"),
            ("[0:00] 100.00%  26 / 26 packs processed", "sorting out data files"),
            ("[0:07] 20.00%  2 / 10 packs repacked", "repacking data files"),
            ("[0:00] 100.00%  4 / 4 old indexes deleted", "updating the index"),
            ("deleting unreferenced packs", "deleting data files"),
            ("removing 16 old packs", "deleting data files"),
            ("[0:00] 100.00%  16 / 16 files deleted", "deleting data files"),
        ] {
            assert_eq!(prune_step(line), Some(step), "{line}");
        }
        assert_eq!(prune_step("remaining:            29 blobs / 40.004 MiB"), None);
        assert_eq!(prune_step("done"), None);

        assert_eq!(prune_freed("total prune:          47 blobs / 60.500 MiB"), Some(63_438_848));
        assert_eq!(prune_freed("total prune:           0 blobs / 0 B"), Some(0));
        assert_eq!(prune_freed("to delete:            47 blobs / 60.008 MiB"), None);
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
        generate_password_file(&d.path().join("sec/repo.password")).unwrap();
        for transport in [RcloneTransport::Stdio, RcloneTransport::Socket] {
            let tools = Tools {
                restic: restic.clone(),
                rclone: rclone.clone(),
                rclone_config: Some(conf.clone()),
                cache_dir: d.path().join("cache"),
                rclone_transport: transport,
                read_concurrency: 4,
                socket_dir: Some(d.path().join("s")),
            };
            let repo = Repo {
                repository: format!("rclone:loc:{}/repo-{transport:?}", d.path().display()),
                password_file: d.path().join("sec/repo.password"),
                connections: 2,
                pack_size_mib: 16,
            };
            let run = async {
                tools.init(&repo).await.expect("restic init");
                let (_tx, cancel) = watch::channel(false);
                let req =
                    BackupRequest { paths: vec![src.display().to_string()], host: "test".into(), ..Default::default() };
                let out = tools.backup(&repo, &req, |_| {}, cancel).await.unwrap();
                assert_eq!(out.exit_code, Some(0), "{transport:?}: {:?}", out.error_text());
                assert!(out.summary.and_then(|s| s.snapshot_id).is_some());
                assert_eq!(tools.snapshots(&repo).await.unwrap().len(), 1);
            };
            tokio::time::timeout(Duration::from_secs(120), run).await.expect("restic hung");
        }
    }

    /// The configured number reaches restic, for backups only.
    #[cfg(unix)]
    #[tokio::test]
    async fn read_concurrency_is_passed_to_backup() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("args");
        let restic = d.path().join("restic");
        std::fs::write(&restic, format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display())).unwrap();
        std::fs::set_permissions(&restic, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = Tools {
            restic,
            rclone: "rclone".into(),
            rclone_config: None,
            cache_dir: d.path().join("cache"),
            rclone_transport: RcloneTransport::Stdio,
            read_concurrency: 7,
            socket_dir: None,
        };
        let repo = Repo {
            repository: "rclone:x:repo".into(),
            password_file: d.path().join("pw"),
            connections: 2,
            pack_size_mib: 16,
        };
        tools.init(&repo).await.expect("init");
        let (_tx, cancel) = watch::channel(false);
        let req = BackupRequest { paths: vec!["/src".into()], host: "h".into(), ..Default::default() };
        tools.backup(&repo, &req, |_| {}, cancel).await.unwrap();
        let args = std::fs::read_to_string(&log).unwrap();
        let (init, backup) = args.trim().split_once('\n').unwrap();
        assert!(!init.contains("--read-concurrency"), "{init}");
        assert!(backup.contains("backup --json --host h --read-concurrency 7 "), "{backup}");
    }

    /// With real restic and rclone (skipped when they're missing): the target's pack size
    /// applies to backups and to what prune repacks.
    #[tokio::test]
    async fn pack_size_applies_to_backup_and_prune() {
        let (Some(restic), Some(rclone)) = (on_path("restic"), on_path("rclone")) else {
            eprintln!("restic or rclone not on PATH – skipping");
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let mut noise = vec![0u8; 80 << 20];
        getrandom::fill(&mut noise).unwrap();
        std::fs::write(d.path().join("data"), noise).unwrap();
        generate_password_file(&d.path().join("pw")).unwrap();
        let conf = d.path().join("rclone.conf");
        std::fs::write(&conf, "").unwrap();
        let tools = Tools {
            restic,
            rclone,
            rclone_config: Some(conf),
            cache_dir: d.path().join("cache"),
            rclone_transport: RcloneTransport::Socket,
            read_concurrency: 4,
            socket_dir: Some(d.path().join("s")),
        };
        let small = Repo {
            repository: format!("rclone::local:{}/repo", d.path().display()),
            password_file: d.path().join("pw"),
            connections: 2,
            pack_size_mib: 4,
        };
        let large = Repo { pack_size_mib: 64, ..small.clone() };
        let largest_pack = || {
            let dirs = std::fs::read_dir(d.path().join("repo/data")).unwrap();
            let packs = dirs.flat_map(|e| std::fs::read_dir(e.unwrap().path()).unwrap());
            packs.map(|e| e.unwrap().metadata().unwrap().len()).max().unwrap()
        };
        let req = BackupRequest {
            paths: vec![d.path().join("data").display().to_string()],
            host: "test".into(),
            ..Default::default()
        };
        let (_tx, rx) = watch::channel(false);
        tools.init(&small).await.expect("restic init");
        let out = tools.backup(&small, &req, |_| {}, rx.clone()).await.unwrap();
        assert_eq!(out.exit_code, Some(exit::OK), "{:?}", out.error_text());
        // a pack is closed once it reaches 4 MiB; the last blob can add up to 8 MiB
        assert!(largest_pack() < 13 << 20, "{}", largest_pack());

        // enough small packs for prune to repack them (it leaves fewer than 10 alone)
        let args = ["prune", "--repack-smaller-than", "30M"].map(String::from);
        let run = tools.run_json(&large, &args, |_| {}, rx).await.unwrap();
        assert_eq!(run.exit_code, Some(exit::OK), "{}", run.error_text());
        // 80 MiB don't fit into one pack of 64 MiB, so at least one has 32 MiB or more
        assert!(largest_pack() >= 32 << 20, "{}", largest_pack());
    }

    /// With real restic and rclone (skipped when they're missing): both transports report how
    /// fast the data goes out, not how fast it is read.
    #[tokio::test]
    async fn backup_reports_transfer_speed() {
        let (Some(restic), Some(rclone)) = (on_path("restic"), on_path("rclone")) else {
            eprintln!("restic or rclone not on PATH – skipping");
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let mut noise = vec![0u8; 24 << 20];
        getrandom::fill(&mut noise).unwrap();
        std::fs::write(d.path().join("data"), noise).unwrap();
        generate_password_file(&d.path().join("pw")).unwrap();
        // without a config file rclone prints a notice, which would count as a message
        let conf = d.path().join("rclone.conf");
        std::fs::write(&conf, "").unwrap();
        let run = |transport: RcloneTransport| {
            let tools = Tools {
                restic: restic.clone(),
                rclone: rclone.clone(),
                rclone_config: Some(conf.clone()),
                cache_dir: d.path().join(format!("cache-{transport:?}")),
                rclone_transport: transport,
                read_concurrency: 4,
                socket_dir: Some(d.path().join("s")),
            };
            let repo = Repo {
                repository: format!("rclone::local:{}/repo-{transport:?}", d.path().display()),
                password_file: d.path().join("pw"),
                connections: 2,
                pack_size_mib: 16,
            };
            let req = BackupRequest {
                paths: vec![d.path().join("data").display().to_string()],
                host: "test".into(),
                limit_upload_kib: Some(2048), // 16.8 Mbit/s: about 12 s
                ..Default::default()
            };
            async move {
                tools.init(&repo).await.expect("restic init");
                let (_tx, cancel) = watch::channel(false);
                let mut seen = vec![];
                let out = tools.backup(&repo, &req, |p| seen.push(p), cancel).await.unwrap();
                assert_eq!(out.exit_code, Some(exit::OK), "{transport:?}: {:?}", out.error_text());
                assert!(out.stderr_tail.is_empty(), "statistics aren't messages: {:?}", out.stderr_tail);
                let last = seen.iter().rev().find_map(|p| p.transfer).expect("no transfer statistics");
                assert!(last.bytes > 8 << 20 && last.bytes < 26 << 20, "{transport:?}: {last:?}");
                for v in [last.current_mbit_s, last.average_mbit_s] {
                    assert!((5.0..30.0).contains(&v), "{transport:?}: {last:?}");
                }
            }
        };
        tokio::join!(run(RcloneTransport::Socket), run(RcloneTransport::Stdio));
    }

    #[test]
    fn rclone_path_of_repository() {
        assert_eq!(rclone_path("rclone:pcloud:restic/n1"), Some("pcloud:restic/n1"));
        assert_eq!(rclone_path("rclone::local:/var/tmp/cb/n1"), Some(":local:/var/tmp/cb/n1"));
        assert_eq!(rclone_path("rclone:"), None);
        assert_eq!(rclone_path("/srv/restic"), None);
        assert_eq!(rclone_path("sftp:host:/x"), None);
    }

    #[test]
    fn rclone_log_prefix_is_stripped() {
        assert_eq!(strip_rclone_log_prefix("2026/12/19 17:00:00 ERROR : config: failed"), "ERROR : config: failed");
        assert_eq!(strip_rclone_log_prefix("Failed to create file system"), "Failed to create file system");
    }

    #[test]
    fn messages_show_the_configured_repository() {
        let b = Backend {
            url: "rest:http+unix:///s/rclone-1.sock:/".into(),
            repository: "rclone:pcloud:restic/n1".into(),
            server: None,
        };
        assert_eq!(
            b.tidy("Fatal: unable to open repository at rest:http+unix:///s/rclone-1.sock:/: 404"),
            "Fatal: unable to open repository at rclone:pcloud:restic/n1: 404"
        );
        let mut out =
            JsonRun { exit_error: Some("at rest:http+unix:///s/rclone-1.sock:/".into()), ..Default::default() };
        out.tidy(&b);
        assert_eq!(out.exit_error.as_deref(), Some("at rclone:pcloud:restic/n1"));
    }

    #[test]
    fn stale_sockets_are_removed() {
        let d = tempfile::tempdir().unwrap();
        for f in ["rclone-ab.sock", "job-1.exclude", "other.sock"] {
            std::fs::write(d.path().join(f), "").unwrap();
        }
        remove_stale_sockets(d.path());
        let mut left: Vec<String> =
            std::fs::read_dir(d.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into()).collect();
        left.sort();
        assert_eq!(left, ["job-1.exclude", "other.sock"]);
    }

    /// `rclone serve restic` processes still running for `needle` (a path only this test uses).
    fn rclone_servers(needle: &str) -> usize {
        let out = std::process::Command::new("pgrep").args(["-f", needle]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).lines().count()
    }

    fn sockets_in(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .map_or(0, |rd| rd.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".sock")).count())
    }

    /// End to end with real restic and rclone (`:local` backend); skipped if they are missing.
    #[tokio::test]
    async fn socket_transport_end_to_end() {
        let (Some(restic), Some(rclone)) = (on_path("restic"), on_path("rclone")) else {
            eprintln!("skipped: restic and rclone needed on PATH");
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let socks = d.path().join("s");
        let tools = Tools {
            restic,
            rclone,
            rclone_config: None,
            cache_dir: d.path().join("cache"),
            rclone_transport: RcloneTransport::Socket,
            read_concurrency: 4,
            socket_dir: Some(socks.clone()),
        };
        let stdio = Tools { rclone_transport: RcloneTransport::Stdio, ..tools.clone() };
        let pw = d.path().join("pw");
        generate_password_file(&pw).unwrap();
        let repo_dir = d.path().join("repo");
        let repo = Repo {
            repository: format!("rclone::local:{}", repo_dir.display()),
            password_file: pw.clone(),
            connections: 4,
            pack_size_mib: 16,
        };
        let data = d.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("a"), "hello").unwrap();
        let (_tx, rx) = watch::channel(false);
        let req = BackupRequest { paths: vec![data.display().to_string()], host: "h".into(), ..Default::default() };

        // a missing repo is reported as such, then created through the socket
        let out = tools.backup(&repo, &req, |_| {}, rx.clone()).await.unwrap();
        assert_eq!(out.exit_code, Some(exit::REPO_MISSING), "{:?}", out.error_text());
        tools.init(&repo).await.unwrap();
        assert!(repo_dir.join("config").is_file(), "repo lives where the rclone: URL says");
        let out = tools.backup(&repo, &req, |_| {}, rx.clone()).await.unwrap();
        assert_eq!(out.exit_code, Some(exit::OK), "{:?}", out.error_text());
        // the same repo through restic's own rclone backend, and back
        assert_eq!(stdio.snapshots(&repo).await.unwrap().len(), 1);
        assert!(stdio.backup(&repo, &req, |_| {}, rx.clone()).await.unwrap().exit_code == Some(exit::OK));
        assert_eq!(tools.snapshots(&repo).await.unwrap().len(), 2);
        let run = tools.run_json(&repo, &["check".to_string()], |_| {}, rx.clone()).await.unwrap();
        assert_eq!(run.exit_code, Some(exit::OK), "{}", run.error_text());
        assert_eq!(sockets_in(&socks), 0, "every call removes its socket");

        // a full ID browses its snapshot; a deleted one fails right away, without retries
        let id = tools.snapshots(&repo).await.unwrap().remove(0).id;
        assert!(!tools.ls(&repo, &id, "/").await.unwrap().is_empty());
        let err = tools.ls(&repo, &"0123456789abcdef".repeat(4), "/").await.unwrap_err().to_string();
        assert!(err.contains("no matching ID found") && !err.contains("retrying"), "{err}");

        // cancel: restic stops, and so does its rclone server
        let big = d.path().join("big");
        std::fs::create_dir(&big).unwrap();
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15; // xorshift: incompressible, no extra dependency
        let noise: Vec<u8> = (0..32 << 20)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        std::fs::write(big.join("b"), noise).unwrap();
        let slow = BackupRequest {
            paths: vec![big.display().to_string()],
            host: "h".into(),
            limit_upload_kib: Some(1024),
            ..Default::default()
        };
        let (tx, rx) = watch::channel(false);
        let t = tools.clone();
        let r = repo.clone();
        let job = tokio::spawn(async move { t.backup(&r, &slow, |_| {}, rx).await });
        let needle = repo_dir.display().to_string();
        let start = std::time::Instant::now();
        while rclone_servers(&needle) == 0 {
            assert!(start.elapsed() < Duration::from_secs(20), "rclone server never started");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        tx.send(true).unwrap();
        let out = job.await.unwrap().unwrap();
        assert!(out.cancelled);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(rclone_servers(&needle), 0, "no rclone left running");
        assert_eq!(sockets_in(&socks), 0, "no socket left behind");

        // a broken remote: rclone's reason, and the repository as configured
        let bad = Repo { repository: "rclone:nosuchremote:x".into(), ..repo.clone() };
        let err = tools.snapshots(&bad).await.unwrap_err().to_string();
        assert!(err.contains("nosuchremote"), "{err}");
        assert!(!err.contains("http+unix"), "{err}");
        assert_eq!(sockets_in(&socks), 0);
    }
}
