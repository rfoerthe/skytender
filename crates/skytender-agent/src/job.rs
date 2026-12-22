//! A single job: backup (creating the password/repo when needed), maintenance
//! (`forget`+`prune`, `check`, `check --read-data-subset`) or restore.
//! The result is always a `JobRecord`.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use chrono::{DateTime, Local, Utc};
use skytender_proto::api::{OVERWRITE_MODES, RestoreRequest, SnapshotInfo};
use skytender_proto::config::{Plan, Retention, Source, Target};
use skytender_proto::event::EventKind;
use skytender_proto::status::{JobKind, JobRecord, JobStatus, Progress, Trigger};
use tokio::sync::watch;

use crate::platform;
use crate::restic::{self, BackupOutcome, BackupRequest, InitError, Repo, Tools, exit};
use crate::store::Store;

#[derive(Clone, Debug)]
pub struct JobSpec {
    pub job_id: i64,
    pub kind: JobKind,
    /// Plan name or task key (`prune:<target>`, `restore:<n>`, `delete:<plan>`).
    pub key: String,
    /// Backup only.
    pub plan: Option<Plan>,
    /// Backup only.
    pub source: Option<Source>,
    /// Prune only: retention for each plan that uses this target.
    pub retention: Vec<(String, Retention)>,
    /// Restore only.
    pub restore: Option<RestoreRequest>,
    pub restore_dir: PathBuf,
    /// Delete only: whose snapshots, and up to when.
    pub delete: Option<(String, DateTime<Utc>)>,
    pub target: Target,
    pub trigger: Trigger,
    pub initial: bool,
    pub started_at: DateTime<Utc>,
    pub node_id: String,
    pub node_name: String,
    pub tools: Tools,
    pub password_file: PathBuf,
    /// Never backed up (database, cache, socket).
    pub state_dir: PathBuf,
    /// Never backed up (passwords of the other repos).
    pub secrets_dir: PathBuf,
}

impl JobSpec {
    pub fn record(&self, status: JobStatus, error: Option<String>) -> JobRecord {
        JobRecord {
            id: self.job_id,
            kind: self.kind,
            plan: self.key.clone(),
            target: self.target.name.clone(),
            trigger: self.trigger,
            initial: self.initial,
            started_at: self.started_at,
            finished_at: Some(Utc::now()),
            status,
            exit_code: None,
            snapshot_id: None,
            files_new: None,
            files_changed: None,
            data_added: None,
            data_added_packed: None,
            bytes_processed: None,
            duration_secs: Some((Utc::now() - self.started_at).as_seconds_f64()),
            retries: 0,
            file_errors: 0,
            error,
            detail: None,
            gave_up: false,
        }
    }

    fn repo(&self) -> Repo {
        Repo {
            repository: self.target.repository(&self.node_id),
            password_file: self.password_file.clone(),
            connections: self.target.connections,
            pack_size_mib: self.target.pack_size_mib,
        }
    }

    /// The repo for `prune`, which restic refuses with fewer than 2 backend connections.
    fn prune_repo(&self) -> Repo {
        let mut repo = self.repo();
        repo.connections = repo.connections.max(2);
        repo
    }
}

/// macOS: even root can only read protected folders (Photos library, Mail, Safari …) with Full Disk Access.
const MACOS_FDA_HINT: &str = "macOS denied access: allow /usr/local/bin/skytender under System Settings → Privacy & Security → \
    Full Disk Access, then run `sudo launchctl kickstart -k system/de.skytender.agent`";

pub type SharedProgress = Arc<Mutex<Option<Progress>>>;

/// Shows `step` as what the job is doing, with `count` (done, total) if there is one. The
/// daemon fills in the elapsed time.
fn show_step(progress: &SharedProgress, step: &str, count: Option<(u64, u64)>) {
    let (done, total) = count.unwrap_or_default();
    *progress.lock().unwrap_or_else(|e| e.into_inner()) = Some(Progress {
        percent_done: if total > 0 { done as f64 / total as f64 } else { 0.0 },
        files_done: done,
        total_files: total,
        step: Some(step.to_string()),
        ..Default::default()
    });
}

/// Stop signals of a job. `cancel` stops it (SIGINT to restic); `shutdown` says the agent is
/// stopping. A job stopped by `cancel` alone was cancelled on request: it ends as
/// `Cancelled`, and a cancelled backup removes the data it uploaded.
#[derive(Clone, Debug)]
pub struct Stop {
    pub cancel: watch::Receiver<bool>,
    pub shutdown: watch::Receiver<bool>,
}

impl Stop {
    /// Cancelled on request (not by the agent shutting down).
    pub fn by_request(&self) -> bool {
        *self.cancel.borrow() && !*self.shutdown.borrow()
    }
}

/// Before a job, a cache only counts as broken if its `version` file is at least this old:
/// another job's restic may be creating its cache at this very moment.
const CACHE_HEAL_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(60);

pub async fn run_job(spec: JobSpec, store: Arc<Store>, progress: SharedProgress, stop: Stop) -> JobRecord {
    // If the remote is missing, restic fails with a hard-to-read rclone message, so report it clearly up front.
    // `:backend` (e.g. `:local`) needs no entry in rclone.conf.
    let rc = spec.tools.rclone_config.as_deref();
    if !spec.target.remote.starts_with(':')
        && let Some(remotes) = restic::try_list_remotes(&spec.tools.rclone, rc).await
        && !remotes.iter().any(|r| r == &spec.target.remote)
    {
        return spec.record(JobStatus::Failed, Some(restic::missing_remote_message(&spec.target.remote, rc)));
    }
    if let Some(msg) = crate::config::expired_central_token(rc, &spec.target.remote) {
        return spec.record(JobStatus::Failed, Some(msg));
    }
    // A cache left broken by a crash would make every run of its repo fail.
    restic::heal_cache_dir_logged(&spec.tools.cache_dir, CACHE_HEAL_MIN_AGE);
    let r = match spec.kind {
        JobKind::Backup => run_backup(&spec, &store, progress, &stop).await,
        JobKind::Prune => run_prune(&spec, &progress, stop.cancel.clone()).await,
        JobKind::Check | JobKind::Verify => run_check(&spec, stop.cancel.clone()).await,
        JobKind::Restore => run_restore(&spec, progress, stop.cancel.clone()).await,
        JobKind::Delete => run_delete(&spec, &progress, stop.cancel.clone()).await,
    };
    let mut rec = match r {
        Ok(rec) => rec,
        Err(e) => spec.record(JobStatus::Failed, Some(format!("{e:#}"))),
    };
    if rec.status == JobStatus::Interrupted && stop.by_request() {
        rec.status = JobStatus::Cancelled;
        rec.error = None;
    }
    rec
}

async fn run_backup(spec: &JobSpec, store: &Store, progress: SharedProgress, stop: &Stop) -> anyhow::Result<JobRecord> {
    let repo = spec.repo();
    let plan = spec.plan.as_ref().context("backup without a plan")?;
    let source = spec.source.as_ref().context("backup without a source")?;

    // 1. New target: generate a password and create the repo.
    let mut initialized = false;
    if !spec.password_file.exists() {
        restic::generate_password_file(&spec.password_file)?;
        match spec.tools.init(&repo).await {
            Ok(()) => {
                initialized = true;
                tracing::warn!(
                    target = %spec.target.name,
                    path = %spec.password_file.display(),
                    "New repo password generated – make sure to back it up (emergency kit)!"
                );
                let _ = store.push_event(EventKind::PasswordGenerated {
                    target: spec.target.name.clone(),
                    path: spec.password_file.display().to_string(),
                });
                let _ = store.push_event(EventKind::RepoInitialized {
                    target: spec.target.name.clone(),
                    repository: repo.repository.clone(),
                });
            }
            Err(e) => {
                let _ = std::fs::remove_file(&spec.password_file);
                let msg = match e {
                    InitError::RepoExists => format!(
                        "A repo already exists at {}, but the password file {} is missing. \
                         Put the password from the emergency kit there.",
                        repo.repository,
                        spec.password_file.display()
                    ),
                    other => other.to_string(),
                };
                return Ok(spec.record(JobStatus::Failed, Some(msg)));
            }
        }
    }

    // 2. Write the exclude file.
    let tmp_dir = spec.state_dir.join("tmp");
    restic::create_private_dir(&tmp_dir)?;
    let exclude_file = tmp_dir.join(format!("job-{}.exclude", spec.job_id));
    write_excludes(spec, source, &exclude_file)?;
    let _cleanup = RemoveOnDrop(exclude_file.clone());

    // 3. Bandwidth: the first rule whose window matches right now.
    let now_local = Local::now().time();
    let bw = plan.bandwidth.iter().find(|r| r.window.is_none_or(|w| w.contains(now_local)));

    let mut tags = vec!["skytender".to_string(), format!("plan:{}", plan.name)];
    tags.extend(plan.tags.iter().cloned());
    let req = BackupRequest {
        paths: source.paths.clone(),
        exclude_file: Some(exclude_file.clone()),
        exclude_caches: source.exclude_caches,
        one_file_system: source.one_file_system,
        host: spec.node_name.clone(),
        tags,
        limit_upload_kib: bw.and_then(|r| r.upload_kib),
        limit_download_kib: bw.and_then(|r| r.download_kib),
    };

    // 4. Backup; on "repo missing" create it once, on "locked" unlock it once.
    let mut unlocked = false;
    let outcome = loop {
        let p = progress.clone();
        let out = spec
            .tools
            .backup(
                &repo,
                &req,
                move |prog| *p.lock().unwrap_or_else(|e| e.into_inner()) = Some(prog),
                stop.cancel.clone(),
            )
            .await?;
        match out.exit_code {
            Some(exit::REPO_MISSING) if !initialized && !out.cancelled => {
                tracing::info!(repo = %repo.repository, "Repo does not exist – creating it");
                spec.tools.init(&repo).await?;
                let _ = store.push_event(EventKind::RepoInitialized {
                    target: spec.target.name.clone(),
                    repository: repo.repository.clone(),
                });
                initialized = true;
            }
            Some(exit::LOCKED) if !unlocked && !out.cancelled => {
                tracing::warn!(repo = %repo.repository, "Repo locked – removing stale locks");
                spec.tools.unlock(&repo).await?;
                unlocked = true;
            }
            _ => break out,
        }
    };
    let mut rec = to_record(spec, &outcome);
    if rec.status == JobStatus::Interrupted && stop.by_request() {
        let (detail, error) = remove_partial_upload(spec, &spec.prune_repo(), &progress, stop.shutdown.clone()).await;
        rec.status = JobStatus::Cancelled;
        rec.detail = Some(detail);
        rec.error = error;
    }
    Ok(rec)
}

/// After a cancelled backup: deletes the pack files it uploaded. They belong to no snapshot,
/// so `prune` drops them; `--max-unused unlimited` keeps it from repacking anything else.
/// This also drops other unreferenced data, as every prune does. Stops on agent shutdown;
/// whatever is left is removed by the target's next prune. Returns (detail, error).
async fn remove_partial_upload(
    spec: &JobSpec,
    repo: &Repo,
    progress: &SharedProgress,
    shutdown: watch::Receiver<bool>,
) -> (String, Option<String>) {
    tracing::info!(task = %spec.key, repo = %repo.repository, "Backup cancelled – removing the data it uploaded");
    // replaces the backup's progress, which would otherwise stay frozen at the point of the cancel
    show_step(progress, "removing the uploaded data", None);
    const LATER: &str = "the target's next prune removes it";
    let (run, freed) = match prune(spec, repo, &["--max-unused", "unlimited"], progress, shutdown).await {
        Ok(r) => r,
        Err(e) => {
            return (
                "Cancelled; the uploaded data could not be removed".into(),
                Some(format!("removing the uploaded data: {e:#} – {LATER}")),
            );
        }
    };
    match run.exit_code {
        _ if run.cancelled => {
            (format!("Cancelled; removing the uploaded data was interrupted by the agent stopping – {LATER}"), None)
        }
        Some(exit::REPO_MISSING) => ("Cancelled – nothing had been uploaded".into(), None),
        Some(exit::OK) => {
            tracing::info!(task = %spec.key, freed, "Data of the cancelled backup removed");
            (format!("Cancelled – {} of uploaded data removed from the target", crate::fmt_bytes(freed)), None)
        }
        _ => {
            let (_, err) = outcome(&run);
            let err = err.unwrap_or_else(|| "unknown error".into());
            tracing::warn!(task = %spec.key, error = %err, "Could not remove the data of the cancelled backup");
            (
                "Cancelled; the uploaded data could not be removed".into(),
                Some(format!("removing the uploaded data: {err} – {LATER}")),
            )
        }
    }
}

/// restic with a single `unlock` on a stale lock (exit 11).
async fn run_unlocking<F>(
    spec: &JobSpec,
    repo: &Repo,
    args: &[String],
    mut on_json: F,
    cancel: watch::Receiver<bool>,
) -> anyhow::Result<restic::JsonRun>
where
    F: FnMut(&serde_json::Value) + Send,
{
    let run = spec.tools.run_json(repo, args, &mut on_json, cancel.clone()).await?;
    if !unlock_after(spec, repo, &run).await? {
        return Ok(run);
    }
    spec.tools.run_json(repo, args, &mut on_json, cancel).await
}

/// [`run_unlocking`] with restic's text output (for its progress).
async fn run_text_unlocking<F>(
    spec: &JobSpec,
    repo: &Repo,
    args: &[String],
    mut on_line: F,
    cancel: watch::Receiver<bool>,
) -> anyhow::Result<restic::JsonRun>
where
    F: FnMut(&str) + Send,
{
    let run = spec.tools.run_text(repo, args, &mut on_line, cancel.clone()).await?;
    if !unlock_after(spec, repo, &run).await? {
        return Ok(run);
    }
    spec.tools.run_text(repo, args, &mut on_line, cancel).await
}

/// Removes stale locks if `run` failed because of a lock; `true`: run it again.
async fn unlock_after(spec: &JobSpec, repo: &Repo, run: &restic::JsonRun) -> anyhow::Result<bool> {
    if run.exit_code != Some(exit::LOCKED) || run.cancelled {
        return Ok(false);
    }
    tracing::warn!(repo = %repo.repository, "Repo locked – removing stale locks");
    spec.tools.unlock(repo).await?;
    Ok(true)
}

/// Status and error text of a maintenance/restore run.
fn outcome(run: &restic::JsonRun) -> (JobStatus, Option<String>) {
    match run.exit_code {
        _ if run.cancelled => (JobStatus::Interrupted, Some("interrupted".into())),
        None | Some(exit::INTERRUPTED) => (JobStatus::Interrupted, Some("interrupted".into())),
        Some(exit::OK) => (JobStatus::Success, None),
        Some(code) => (
            JobStatus::Failed,
            Some(
                format!("restic exit {code} ({}): {}", exit::describe(code), run.error_text())
                    .trim_end_matches(": ")
                    .to_string(),
            ),
        ),
    }
}

fn u(v: &serde_json::Value, path: &[&str]) -> u64 {
    path.iter().try_fold(v, |acc, k| acc.get(k)).and_then(|x| x.as_u64()).unwrap_or(0)
}

/// How often `prune` is repeated when the backend still lists a snapshot that
/// `forget` just deleted, and how long to wait before each repeat.
const STALE_LISTING_RETRIES: u32 = 2;
const STALE_LISTING_DELAY: std::time::Duration = std::time::Duration::from_secs(45);

/// Some backends (Internxt) keep listing deleted files for a short while, so a
/// `prune` right after `forget` can find a snapshot it can no longer load. restic
/// then stops with "failed loading snapshot … does not exist"; a later run works.
fn stale_snapshot_listing(run: &restic::JsonRun) -> bool {
    if run.exit_code != Some(exit::FATAL) {
        return false;
    }
    let text = run.error_text();
    text.contains("failed loading snapshot") && text.contains("does not exist")
}

/// Sleeps for `d`; returns `true` early if the job is cancelled meanwhile.
async fn wait_or_cancel(d: std::time::Duration, cancel: &mut watch::Receiver<bool>) -> bool {
    if *cancel.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(d) => false,
        Ok(_) = cancel.wait_for(|c| *c) => true,
    }
}

/// `prune` with its progress. Returns the run and the bytes it freed.
async fn prune(
    spec: &JobSpec,
    repo: &Repo,
    options: &[&str],
    progress: &SharedProgress,
    cancel: watch::Receiver<bool>,
) -> anyhow::Result<(restic::JsonRun, u64)> {
    let args: Vec<String> = ["prune"].iter().chain(options).map(|s| s.to_string()).collect();
    let mut freed = 0;
    let on_line = |l: &str| {
        if let Some(step) = restic::prune_step(l) {
            show_step(progress, step, restic::parse_count(l).map(|(done, total, _)| (done, total)));
        } else if let Some(b) = restic::prune_freed(l) {
            freed = b;
        }
    };
    let run = run_text_unlocking(spec, repo, &args, on_line, cancel).await?;
    Ok((run, freed))
}

/// `prune` after a `forget`, repeated while the backend still lists deleted snapshots.
/// Returns the last run and the bytes it freed. `None`: stopped while waiting to repeat it.
async fn prune_settled(
    spec: &JobSpec,
    repo: &Repo,
    progress: &SharedProgress,
    mut cancel: watch::Receiver<bool>,
) -> anyhow::Result<Option<(restic::JsonRun, u64)>> {
    let mut attempt = 0;
    loop {
        let (run, freed) = prune(spec, repo, &[], progress, cancel.clone()).await?;
        if attempt == STALE_LISTING_RETRIES || run.cancelled || !stale_snapshot_listing(&run) {
            return Ok(Some((run, freed)));
        }
        attempt += 1;
        tracing::warn!(
            repo = %repo.repository,
            attempt,
            "prune saw a snapshot that no longer exists (backend listing lags behind forget) – retrying in {} s",
            STALE_LISTING_DELAY.as_secs()
        );
        show_step(progress, "waiting for the storage to update its file list", None);
        if wait_or_cancel(STALE_LISTING_DELAY, &mut cancel).await {
            return Ok(None);
        }
    }
}

/// `restic forget` for one plan. By default restic applies the rules to each combination of
/// folders separately, so after a change of the source's paths the old snapshots would keep a full
/// set of their own forever: all snapshots of the plan are one group.
fn forget_args(host: &str, plan: &str, r: &skytender_proto::config::Retention) -> Vec<String> {
    let mut args = vec!["forget".to_string(), "--host".into(), host.into(), "--tag".into(), format!("plan:{plan}")];
    args.extend(["--group-by".into(), String::new()]);
    for (rule, n) in [("daily", r.daily), ("weekly", r.weekly), ("monthly", r.monthly), ("yearly", r.yearly)] {
        args.extend([format!("--keep-{rule}"), n.to_string()]);
    }
    args
}

/// `forget` for each plan with its retention, then a single `prune`.
async fn run_prune(
    spec: &JobSpec,
    progress: &SharedProgress,
    cancel: watch::Receiver<bool>,
) -> anyhow::Result<JobRecord> {
    let repo = spec.prune_repo();
    show_step(progress, "removing expired snapshots", None);
    let mut removed = 0usize;
    let mut kept_all = Vec::new();
    for (plan, r) in &spec.retention {
        if r.daily + r.weekly + r.monthly + r.yearly == 0 {
            kept_all.push(plan.clone()); // no rule → keep everything
            continue;
        }
        let args = forget_args(&spec.node_name, plan, r);
        let mut n = 0;
        let run = run_unlocking(
            spec,
            &repo,
            &args,
            |v| {
                if let Some(groups) = v.as_array() {
                    n += groups
                        .iter()
                        .map(|g| g.get("remove").and_then(|r| r.as_array()).map_or(0, |r| r.len()))
                        .sum::<usize>();
                }
            },
            cancel.clone(),
        )
        .await?;
        if run.exit_code == Some(exit::REPO_MISSING) {
            let mut rec = spec.record(JobStatus::Success, None);
            rec.detail = Some("skipped – repo does not exist yet".into());
            return Ok(rec);
        }
        let (status, err) = outcome(&run);
        if status != JobStatus::Success {
            let mut rec = spec.record(status, err.map(|e| format!("forget {plan}: {e}")));
            rec.exit_code = run.exit_code;
            return Ok(rec);
        }
        removed += n;
    }
    let Some((run, freed)) = prune_settled(spec, &repo, progress, cancel).await? else {
        let mut rec = spec.record(JobStatus::Interrupted, Some("interrupted".into()));
        rec.detail = Some(format!("{removed} snapshot(s) removed, prune interrupted"));
        return Ok(rec);
    };
    let (status, err) = outcome(&run);
    let mut rec = spec.record(status, err.map(|e| format!("prune: {e}")));
    rec.exit_code = run.exit_code;
    let mut detail = format!("{removed} snapshot(s) removed, {} freed", crate::fmt_bytes(freed));
    if !kept_all.is_empty() {
        detail.push_str(&format!(" (no retention rule: {})", kept_all.join(", ")));
    }
    rec.detail = Some(detail);
    rec.bytes_processed = Some(freed);
    Ok(rec)
}

/// Snapshot IDs per `forget` call (they go on the command line).
const FORGET_CHUNK: usize = 200;

/// Deletes all backups of one plan: `forget` for exactly its snapshots, then `prune`. The
/// repo itself stays, also when it's empty afterwards; snapshots of other plans are kept.
/// Running it again after a failure picks up where it stopped.
async fn run_delete(
    spec: &JobSpec,
    progress: &SharedProgress,
    cancel: watch::Receiver<bool>,
) -> anyhow::Result<JobRecord> {
    let (plan, until) = spec.delete.as_ref().context("deletion without a plan")?;
    if !spec.password_file.exists() {
        bail!("the password file {} is missing", spec.password_file.display());
    }
    let repo = spec.prune_repo();
    let failed = |run: &restic::JsonRun, what: &str, removed: usize| {
        let (status, err) = outcome(run);
        let mut rec = spec.record(status, err.map(|e| format!("{what}: {e}")));
        rec.exit_code = run.exit_code;
        if removed > 0 {
            rec.detail = Some(format!("{removed} snapshot(s) removed, their data not yet"));
        }
        rec
    };

    show_step(progress, "listing the snapshots", None);
    let mut listed: anyhow::Result<Vec<SnapshotInfo>> = Ok(vec![]);
    let args: Vec<String> = ["--no-lock", "snapshots"].iter().map(|s| s.to_string()).collect();
    let on_list = |v: &serde_json::Value| {
        if v.is_array() {
            listed = serde_json::from_value(v.clone()).context("restic snapshots: unreadable output");
        }
    };
    let run = run_unlocking(spec, &repo, &args, on_list, cancel.clone()).await?;
    if run.exit_code == Some(exit::REPO_MISSING) {
        let mut rec = spec.record(JobStatus::Success, None);
        rec.detail = Some("nothing to delete – the repo does not exist".into());
        return Ok(rec);
    }
    if outcome(&run).0 != JobStatus::Success {
        return Ok(failed(&run, "snapshots", 0));
    }
    let ids = restic::plan_snapshots(&listed?, plan, *until);
    tracing::info!(%plan, repo = %repo.repository, snapshots = ids.len(), "Deleting all backups of the plan");

    let show_forgotten = |n: usize| show_step(progress, "removing the snapshots", Some((n as u64, ids.len() as u64)));
    show_forgotten(0);
    let mut removed = 0;
    for chunk in ids.chunks(FORGET_CHUNK) {
        let mut args = vec!["forget".to_string()];
        args.extend_from_slice(chunk);
        let on_line = |l: &str| {
            if let Some((done, _, _)) = restic::parse_count(l) {
                show_forgotten(removed + done as usize);
            }
        };
        let run = run_text_unlocking(spec, &repo, &args, on_line, cancel.clone()).await?;
        if outcome(&run).0 != JobStatus::Success {
            return Ok(failed(&run, "forget", removed));
        }
        removed += chunk.len();
    }
    let Some((run, freed)) = prune_settled(spec, &repo, progress, cancel).await? else {
        let mut rec = spec.record(JobStatus::Interrupted, Some("interrupted".into()));
        rec.detail = Some(format!("{removed} snapshot(s) removed, their data not yet"));
        return Ok(rec);
    };
    if outcome(&run).0 != JobStatus::Success {
        return Ok(failed(&run, "prune", removed));
    }
    let mut rec = spec.record(JobStatus::Success, None);
    rec.exit_code = run.exit_code;
    rec.detail = Some(format!("{plan}: {removed} snapshot(s) removed, {} freed", crate::fmt_bytes(freed)));
    rec.bytes_processed = Some(freed);
    Ok(rec)
}

/// `check` or `check --read-data-subset`.
async fn run_check(spec: &JobSpec, cancel: watch::Receiver<bool>) -> anyhow::Result<JobRecord> {
    let repo = spec.repo();
    let mut args = vec!["check".to_string()];
    let subset = spec.target.maintenance.verify_subset.trim().to_string();
    if spec.kind == JobKind::Verify {
        args.push(format!("--read-data-subset={subset}"));
    }
    let run = run_unlocking(spec, &repo, &args, |_| {}, cancel).await?;
    if run.exit_code == Some(exit::REPO_MISSING) {
        let mut rec = spec.record(JobStatus::Success, None);
        rec.detail = Some("skipped – repo does not exist yet".into());
        return Ok(rec);
    }
    let errors = run.summary.as_ref().map(|s| u(s, &["num_errors"])).unwrap_or(0);
    let broken =
        run.summary.as_ref().and_then(|s| s.get("broken_packs")).and_then(|b| b.as_array()).map_or(0, |b| b.len());
    let repair =
        run.summary.as_ref().and_then(|s| s.get("suggest_repair_index")).and_then(|v| v.as_bool()).unwrap_or(false);
    let (mut status, mut err) = outcome(&run);
    if status == JobStatus::Success && errors > 0 {
        status = JobStatus::Failed;
        err = Some(format!("{errors} error(s) found"));
    }
    if repair {
        err = Some(format!("{} – restic recommends `repair index`", err.unwrap_or_default()));
    }
    let mut rec = spec.record(status, err);
    rec.exit_code = run.exit_code;
    rec.detail = Some(match (spec.kind, status) {
        (JobKind::Verify, JobStatus::Success) => format!("Read a {subset} sample: no errors"),
        (_, JobStatus::Success) => "Repo structure OK".into(),
        _ if broken > 0 => format!("{errors} error(s), {broken} damaged pack file(s)"),
        _ => format!("{errors} error(s)"),
    });
    Ok(rec)
}

/// Default destination folder for a restore.
pub fn default_restore_dest(restore_dir: &std::path::Path, snapshot: &str) -> PathBuf {
    let short: String = snapshot.chars().take(8).collect();
    restore_dir.join(format!("{}-{short}", Local::now().format("%Y%m%d-%H%M%S")))
}

/// Restore on the node.
async fn run_restore(
    spec: &JobSpec,
    progress: SharedProgress,
    cancel: watch::Receiver<bool>,
) -> anyhow::Result<JobRecord> {
    let req = spec.restore.as_ref().context("restore without a request")?;
    let repo = spec.repo();
    if !OVERWRITE_MODES.contains(&req.overwrite.as_str()) {
        bail!("unknown overwrite mode '{}'", req.overwrite);
    }
    if req.include.is_empty() {
        bail!("nothing selected");
    }
    for p in &req.include {
        if !p.starts_with('/') || p.split('/').any(|c| c == "..") {
            bail!("invalid path in snapshot: {p}");
        }
    }
    let custom = req.destination.as_deref().map(str::trim).filter(|d| !d.is_empty());
    let dest = match custom {
        Some(d) => PathBuf::from(d),
        None => default_restore_dest(&spec.restore_dir, &req.snapshot),
    };
    if !dest.is_absolute() {
        bail!("destination path must be absolute: {}", dest.display());
    }
    if !dest.exists() {
        // The restore directory is private (other users must not read restored data); a
        // destination someone picked is created like the folder it is in.
        if custom.is_some() {
            restic::create_dir_like_parent(&dest)?;
        } else {
            restic::create_private_dir(&dest)?;
        }
    }
    let mut args = vec![
        "restore".to_string(),
        req.snapshot.clone(),
        "--target".into(),
        dest.display().to_string(),
        "--overwrite".into(),
        req.overwrite.clone(),
    ];
    if !req.include.iter().any(|p| p == "/") {
        for p in &req.include {
            args.push("--include".into());
            args.push(p.clone());
        }
    }
    tracing::info!(snapshot = %req.snapshot, dest = %dest.display(), include = ?req.include, "Restore starting");
    let run = run_unlocking(
        spec,
        &repo,
        &args,
        |v| {
            if v.get("message_type").and_then(|m| m.as_str()) == Some("status") {
                *progress.lock().unwrap_or_else(|e| e.into_inner()) = Some(Progress {
                    percent_done: v.get("percent_done").and_then(|x| x.as_f64()).unwrap_or(0.0),
                    bytes_done: u(v, &["bytes_restored"]),
                    total_bytes: u(v, &["total_bytes"]),
                    files_done: u(v, &["files_restored"]),
                    total_files: u(v, &["total_files"]),
                    seconds_elapsed: u(v, &["seconds_elapsed"]),
                    seconds_remaining: v.get("seconds_remaining").and_then(|x| x.as_u64()),
                    ..Default::default()
                });
            }
        },
        cancel,
    )
    .await?;
    let (status, err) = outcome(&run);
    let mut rec = spec.record(status, err);
    rec.exit_code = run.exit_code;
    rec.snapshot_id = Some(req.snapshot.clone());
    let (files, bytes) =
        run.summary.as_ref().map(|s| (u(s, &["total_files"]), u(s, &["bytes_restored"]))).unwrap_or((0, 0));
    rec.files_new = Some(files);
    rec.bytes_processed = Some(bytes);
    rec.detail = Some(format!("{files} file(s), {} → {}", crate::fmt_bytes(bytes), dest.display()));
    Ok(rec)
}

fn to_record(spec: &JobSpec, out: &BackupOutcome) -> JobRecord {
    let status = match out.exit_code {
        // restic may have saved the snapshot just before the stop signal arrived
        _ if out.cancelled && out.summary.is_none() => JobStatus::Interrupted,
        None | Some(exit::INTERRUPTED) => JobStatus::Interrupted,
        Some(exit::OK) => JobStatus::Success,
        Some(exit::INCOMPLETE) => JobStatus::Warning,
        Some(_) => JobStatus::Failed,
    };
    let error = match status {
        JobStatus::Success => None,
        JobStatus::Warning => {
            let mut samples: Vec<&str> = Vec::new();
            for e in &out.error_samples {
                if !samples.contains(&e.as_str()) {
                    samples.push(e);
                }
            }
            let mut msg = format!(
                "{} file(s) unreadable: {}",
                out.file_errors,
                samples.iter().take(3).copied().collect::<Vec<_>>().join("; ")
            );
            if cfg!(target_os = "macos") && samples.iter().any(|e| e.contains("operation not permitted")) {
                msg.push_str(&format!(" – {}", MACOS_FDA_HINT));
            }
            Some(msg)
        }
        JobStatus::Interrupted => Some(if spec.initial {
            "Initial backup interrupted – will resume on the next run".into()
        } else {
            "interrupted".into()
        }),
        _ => {
            let code = out.exit_code.unwrap_or(-1);
            let detail = out.error_text().unwrap_or_default();
            Some(format!("restic exit {code} ({}): {detail}", exit::describe(code)).trim_end_matches(": ").to_string())
        }
    };
    let mut rec = spec.record(status, error);
    rec.exit_code = out.exit_code;
    rec.retries = out.retries;
    rec.file_errors = out.file_errors;
    if let Some(s) = &out.summary {
        rec.snapshot_id = s.snapshot_id.clone();
        rec.files_new = Some(s.files_new);
        rec.files_changed = Some(s.files_changed);
        rec.data_added = Some(s.data_added);
        rec.data_added_packed = s.data_added_packed;
        rec.bytes_processed = Some(s.total_bytes_processed);
        if s.total_duration > 0.0 {
            rec.duration_secs = Some(s.total_duration);
        }
    }
    rec
}

fn write_excludes(spec: &JobSpec, source: &Source, path: &std::path::Path) -> std::io::Result<()> {
    let mut f = std::fs::File::create(path)?;
    writeln!(f, "# generated by Skytender for {}", spec.key)?;
    writeln!(f, "{}", spec.state_dir.display())?;
    writeln!(f, "{}", spec.secrets_dir.display())?;
    if source.default_excludes {
        for e in platform::default_excludes() {
            if shadows_source(e, &source.paths) {
                writeln!(f, "# {e} skipped: contains an explicitly selected source")?;
                continue;
            }
            writeln!(f, "{e}")?;
        }
    }
    for e in &source.excludes {
        writeln!(f, "{e}")?;
    }
    Ok(())
}

/// Would a default exclude (without wildcards) swallow an explicitly selected source
/// entirely? Example: exclude `/var/tmp`, source `/var/tmp/project`.
fn shadows_source(exclude: &str, paths: &[String]) -> bool {
    if exclude.contains(['*', '?', '[']) {
        return false;
    }
    let ex = exclude.trim_end_matches('/');
    paths.iter().any(|p| {
        let p = p.trim_end_matches('/');
        p == ex || p.starts_with(&format!("{ex}/"))
    })
}

struct RemoveOnDrop(PathBuf);
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::restic::Summary;

    fn spec(initial: bool) -> JobSpec {
        JobSpec {
            job_id: 1,
            kind: JobKind::Backup,
            key: "p".into(),
            plan: Some(
                toml::from_str(
                    r#"name = "p"
source = "s"
target = "t"
schedule = { every = "1h" }"#,
                )
                .unwrap(),
            ),
            source: Some(
                toml::from_str(
                    r#"name = "s"
paths = ["/x"]"#,
                )
                .unwrap(),
            ),
            retention: vec![],
            restore: None,
            restore_dir: "/tmp".into(),
            delete: None,
            target: toml::from_str(
                r#"name = "t"
remote = "r""#,
            )
            .unwrap(),
            trigger: Trigger::Schedule,
            initial,
            started_at: Utc::now(),
            node_id: "n".into(),
            node_name: "host".into(),
            tools: Tools {
                restic: "/bin/false".into(),
                rclone: "/bin/false".into(),
                rclone_config: None,
                cache_dir: "/tmp".into(),
                rclone_transport: Default::default(),
                read_concurrency: 4,
                socket_dir: None,
            },
            password_file: "/nonexistent".into(),
            state_dir: "/var/lib/skytender".into(),
            secrets_dir: "/etc/skytender/secrets".into(),
        }
    }

    #[test]
    fn retention_covers_all_snapshots_of_a_plan() {
        let r = skytender_proto::config::Retention { daily: 7, weekly: 4, monthly: 12, yearly: 0 };
        let args = forget_args("host", "docs", &r).join(" ");
        assert_eq!(
            args,
            "forget --host host --tag plan:docs --group-by  --keep-daily 7 --keep-weekly 4 --keep-monthly 12 --keep-yearly 0"
        );
    }

    #[test]
    fn warning_dedups_samples_and_hints_fda() {
        let e = "/Users/x/Music/Music: open /Users/x/Music/Music: operation not permitted".to_string();
        let warn = BackupOutcome {
            exit_code: Some(3),
            file_errors: 2,
            error_samples: vec![e.clone(), e.clone()],
            ..Default::default()
        };
        let msg = to_record(&spec(false), &warn).error.unwrap();
        assert_eq!(msg.matches("operation not permitted").count(), 1);
        assert_eq!(msg.contains("Full Disk Access"), cfg!(target_os = "macos"));
    }

    #[test]
    fn exit_code_mapping() {
        let ok = BackupOutcome {
            exit_code: Some(0),
            summary: Some(Summary {
                snapshot_id: Some("abc".into()),
                files_new: 2,
                total_duration: 3.0,
                ..Default::default()
            }),
            ..Default::default()
        };
        let r = to_record(&spec(false), &ok);
        assert_eq!((r.status, r.snapshot_id.as_deref(), r.duration_secs), (JobStatus::Success, Some("abc"), Some(3.0)));

        let warn = BackupOutcome {
            exit_code: Some(3),
            file_errors: 2,
            error_samples: vec!["/a: denied".into()],
            ..Default::default()
        };
        let r = to_record(&spec(false), &warn);
        assert_eq!(r.status, JobStatus::Warning);
        assert!(r.error.unwrap().starts_with("2 file(s)"));

        let cancelled = BackupOutcome { exit_code: Some(1), cancelled: true, ..Default::default() };
        let r = to_record(&spec(true), &cancelled);
        assert_eq!(r.status, JobStatus::Interrupted);
        assert!(r.error.unwrap().contains("resume"));

        let pw = BackupOutcome {
            exit_code: Some(12),
            stderr_tail: vec!["Fatal: wrong password or no key found".into()],
            ..Default::default()
        };
        let r = to_record(&spec(false), &pw);
        assert_eq!(r.status, JobStatus::Failed);
        assert!(r.error.unwrap().contains("wrong repo password"));
    }

    #[test]
    fn default_exclude_never_hides_explicit_source() {
        let paths = vec!["/var/tmp/project".to_string(), "/home/me".to_string()];
        assert!(shadows_source("/var/tmp", &paths));
        assert!(shadows_source("/var/tmp/", &paths));
        assert!(!shadows_source("/var/tm", &paths), "whole path components only");
        assert!(!shadows_source("/home/*/.cache", &paths), "patterns stay active");
        assert!(!shadows_source("/proc", &paths));
    }

    #[test]
    fn excludes_contain_state_and_secrets() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("ex");
        let s = spec(false);
        let mut src = s.source.clone().unwrap();
        src.excludes = vec!["**/node_modules".into()];
        write_excludes(&s, &src, &p).unwrap();
        let text = std::fs::read_to_string(p).unwrap();
        for needle in
            ["/var/lib/skytender", "/etc/skytender/secrets", "**/node_modules", platform::default_excludes()[0]]
        {
            assert!(text.contains(needle), "{needle}");
        }
    }

    #[test]
    fn detects_stale_snapshot_listing() {
        let run = |code, line: &str| restic::JsonRun {
            exit_code: Some(code),
            stderr_tail: vec![line.into()],
            ..Default::default()
        };
        let stale =
            "Fatal: failed loading snapshot: failed to load snapshot 54799d84: <snapshot/54799d842a> does not exist";
        assert!(stale_snapshot_listing(&run(exit::FATAL, stale)));
        assert!(!stale_snapshot_listing(&run(exit::LOCKED, stale)));
        assert!(!stale_snapshot_listing(&run(exit::FATAL, "Fatal: pack 7a4d: does not exist")));
        assert!(!stale_snapshot_listing(&run(exit::OK, "")));
    }

    #[tokio::test]
    async fn wait_or_cancel_stops_early() {
        let (tx, mut rx) = watch::channel(false);
        tokio::spawn(async move { tx.send(true) });
        let t = std::time::Instant::now();
        assert!(wait_or_cancel(std::time::Duration::from_secs(30), &mut rx).await);
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        let (_tx, mut rx) = watch::channel(false);
        assert!(!wait_or_cancel(std::time::Duration::from_millis(10), &mut rx).await);
    }

    #[test]
    fn snapshot_saved_before_the_stop_counts() {
        let late = BackupOutcome {
            exit_code: Some(0),
            cancelled: true,
            summary: Some(Summary { snapshot_id: Some("abc".into()), ..Default::default() }),
            ..Default::default()
        };
        assert_eq!(to_record(&spec(false), &late).status, JobStatus::Success);
    }

    fn on_path(name: &str) -> Option<PathBuf> {
        std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
    }

    /// Size of the complete files below `dir` (not rclone's in-flight `*.partial` uploads).
    fn bytes_under(dir: &std::path::Path) -> u64 {
        let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
        rd.flatten()
            .map(|e| match e.path() {
                p if p.is_dir() => bytes_under(&p),
                p if p.to_string_lossy().ends_with(".partial") => 0,
                p => p.metadata().map_or(0, |m| m.len()),
            })
            .sum()
    }

    /// End to end with real restic and rclone (`:local` backend); skipped if they are missing.
    /// Two plans share a repo: only the snapshots and data of the deleted one go, and neither
    /// does a snapshot taken after the request.
    #[tokio::test]
    async fn delete_removes_only_the_plans_backups() {
        let (Some(restic), Some(rclone)) = (on_path("restic"), on_path("rclone")) else {
            eprintln!("skipped: restic and rclone needed on PATH");
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let mut s = spec(false);
        s.target = toml::from_str(&format!(
            "name = \"t\"\nremote = \":local\"\nconnections = 1\nbase_path = \"{}\"",
            d.path().join("repo").display()
        ))
        .unwrap();
        s.tools = Tools {
            restic,
            rclone,
            rclone_config: None,
            cache_dir: d.path().join("cache"),
            rclone_transport: Default::default(),
            read_concurrency: 4,
            socket_dir: Some(d.path().join("s")),
        };
        s.password_file = d.path().join("pw");
        s.state_dir = d.path().join("state");
        s.secrets_dir = d.path().join("secrets");
        let store = Arc::new(Store::open_in_memory().unwrap());
        let progress = SharedProgress::default();
        let go = |s: JobSpec| {
            let (store, progress) = (store.clone(), progress.clone());
            async move {
                let ((_c, cancel), (_s, shutdown)) = (watch::channel(false), watch::channel(false));
                run_job(s, store, progress, Stop { cancel, shutdown }).await
            }
        };
        // "keep" backs up one file, "gone" that file (shared data) and a big one of its own.
        let noise = |seed: u64, len: usize| -> Vec<u8> {
            let mut x = seed;
            let mut next = || {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            };
            (0..len).map(|_| next()).collect()
        };
        let (shared, own) = (d.path().join("shared"), d.path().join("own"));
        std::fs::write(&shared, noise(1, 1 << 20)).unwrap();
        std::fs::write(&own, noise(2, 3 << 20)).unwrap();
        let backup = |plan: &str, paths: &[&PathBuf]| {
            let mut b = s.clone();
            b.plan.as_mut().unwrap().name = plan.into();
            b.source.as_mut().unwrap().paths = paths.iter().map(|p| p.display().to_string()).collect();
            b
        };
        for (plan, paths) in [("keep", vec![&shared]), ("gone", vec![&shared, &own]), ("gone", vec![&shared, &own])] {
            let rec = go(backup(plan, &paths)).await;
            assert_eq!(rec.status, JobStatus::Success, "{rec:?}");
        }
        let requested = Utc::now();
        let repo = s.prune_repo();
        let plans = || async {
            let mut v: Vec<String> =
                s.tools.snapshots(&repo).await.unwrap().iter().map(|x| x.plan().unwrap().to_string()).collect();
            v.sort();
            v
        };

        let r = s.tools.reclaimable(&repo, "gone").await.unwrap();
        assert_eq!(r.snapshots, 2);
        let (freed, left) = (r.freed.unwrap(), r.remaining.unwrap());
        assert!((3 << 20..4 << 20).contains(&freed), "only the data of its own: {freed}");
        assert!((1 << 20..2 << 20).contains(&left), "{left}");
        assert_eq!(s.tools.reclaimable(&repo, "nobody").await.unwrap(), Default::default());
        assert_eq!(plans().await, ["gone", "gone", "keep"], "a dry run changes nothing");

        // A new plan of the same name, made after the request, keeps its backup.
        let rec = go(backup("gone", &[&shared])).await;
        assert_eq!(rec.status, JobStatus::Success, "{rec:?}");
        let mut del = s.clone();
        (del.kind, del.key, del.delete) = (JobKind::Delete, "delete:gone".into(), Some(("gone".into(), requested)));
        let rec = go(del.clone()).await;
        assert_eq!(rec.status, JobStatus::Success, "{rec:?}");
        assert!(rec.detail.as_deref().unwrap().contains("2 snapshot(s) removed"), "{rec:?}");
        assert!((3 << 20..4 << 20).contains(&rec.bytes_processed.unwrap()), "{rec:?}");
        let last = progress.lock().unwrap().clone().unwrap();
        assert_eq!(last.step.as_deref(), Some("deleting data files"), "{last:?}");
        assert!(last.total_files > 0 && last.files_done == last.total_files && last.percent_done == 1.0, "{last:?}");
        assert_eq!(plans().await, ["gone", "keep"]);

        // Again (as after an interruption): nothing left to do, no error.
        let rec = go(del.clone()).await;
        assert_eq!(rec.status, JobStatus::Success, "{rec:?}");
        assert!(rec.detail.as_deref().unwrap().contains("0 snapshot(s) removed"), "{rec:?}");

        // The last plan: the repo is empty afterwards but stays usable.
        del.delete = Some(("gone".into(), Utc::now()));
        assert_eq!(go(del.clone()).await.status, JobStatus::Success);
        del.delete = Some(("keep".into(), Utc::now()));
        let r = s.tools.reclaimable(&repo, "keep").await.unwrap();
        assert_eq!(r.remaining, Some(0));
        assert_eq!(go(del).await.status, JobStatus::Success);
        assert!(plans().await.is_empty());
        assert_eq!(go(backup("keep", &[&shared])).await.status, JobStatus::Success);
    }

    /// End to end with real restic and rclone (`:local` backend); skipped if they are missing.
    /// A cancel removes the uploaded packs; an agent shutdown keeps them for the next run.
    #[tokio::test]
    async fn cancelled_backup_removes_its_upload() {
        let (Some(restic), Some(rclone)) = (on_path("restic"), on_path("rclone")) else {
            eprintln!("skipped: restic and rclone needed on PATH");
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let data = d.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15; // xorshift: incompressible, no extra dependency
        for i in 0..16 {
            let buf: Vec<u8> = (0..4 << 20)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            std::fs::write(data.join(format!("f{i}")), buf).unwrap();
        }
        let mut s = spec(false);
        s.source.as_mut().unwrap().paths = vec![data.display().to_string()];
        s.plan.as_mut().unwrap().bandwidth =
            vec![skytender_proto::config::BandwidthRule { window: None, upload_kib: Some(8192), download_kib: None }];
        s.target = toml::from_str(&format!(
            "name = \"t\"\nremote = \":local\"\nconnections = 1\nbase_path = \"{}\"",
            d.path().join("repo").display()
        ))
        .unwrap();
        s.tools = Tools {
            restic,
            rclone,
            rclone_config: None,
            cache_dir: d.path().join("cache"),
            rclone_transport: Default::default(),
            read_concurrency: 4,
            socket_dir: Some(d.path().join("s")),
        };
        s.password_file = d.path().join("pw");
        s.state_dir = d.path().join("state");
        s.secrets_dir = d.path().join("secrets");
        let packs = d.path().join("repo").join(&s.node_id).join("data");
        let store = Arc::new(Store::open_in_memory().unwrap());

        // Starts the backup, waits until a full pack (16 MiB) is uploaded, then stops it. With one
        // connection at most one pack is in flight, and rclone deletes that one when restic stops.
        let progress = SharedProgress::default();
        let run = |shutdown: bool| {
            let (s, store, packs, progress) = (s.clone(), store.clone(), packs.clone(), progress.clone());
            async move {
                let (cancel_tx, cancel) = watch::channel(false);
                let (shutdown_tx, sd) = watch::channel(false);
                let job = tokio::spawn(run_job(s, store, progress, Stop { cancel, shutdown: sd }));
                let t = std::time::Instant::now();
                while bytes_under(&packs) < 20 << 20 {
                    assert!(t.elapsed().as_secs() < 60, "no pack uploaded");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                if shutdown {
                    shutdown_tx.send(true).unwrap();
                }
                cancel_tx.send(true).unwrap();
                job.await.unwrap()
            }
        };

        let rec = run(false).await;
        assert_eq!(rec.status, JobStatus::Cancelled, "{rec:?}");
        assert_eq!(rec.error, None);
        assert!(rec.detail.as_deref().unwrap().contains("removed from the target"), "{rec:?}");
        assert!(!rec.detail.as_deref().unwrap().contains("– 0 B"), "{rec:?}");
        let last = progress.lock().unwrap().clone().unwrap();
        assert_eq!(last.step.as_deref(), Some("deleting data files"), "{last:?}");
        assert!(last.total_files > 0 && last.files_done == last.total_files, "{last:?}");
        assert_eq!(bytes_under(&packs), 0, "the cancelled backup's packs are gone");
        assert!(packs.parent().unwrap().join("config").is_file(), "the repo itself stays");

        let rec = run(true).await;
        assert_eq!(rec.status, JobStatus::Interrupted, "{rec:?}");
        assert!(bytes_under(&packs) >= 16 << 20, "an agent shutdown keeps the upload for the next run");
    }
}
