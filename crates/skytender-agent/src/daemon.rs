//! The agent daemon: scheduler loop, job management, control socket, signals.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use skytender_pki::discovery::{Announcement, Announcer, UNPAIRED};
use skytender_proto::api::{ConfigConflict, ManagedConfig, NodeStatus};
use skytender_proto::config::Target;
use skytender_proto::event::EventKind;
use skytender_proto::status::{
    AgentStatus, JobKind, JobRecord, JobStatus, PlanStatus, PowerInfo, Progress, RunningJob, Trigger, WaitingRestore,
};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};

use crate::config::{self, Loaded, Task};
use crate::control::{self, ErrorKind, Request, Response};
use crate::identity::Identity;
use crate::job::{self, JobSpec, SharedProgress};
use crate::restic;
use crate::schedule::{Decision, blocked_by};
use crate::store::{Deletion, QueuedRestore, Store};
use crate::{fmt_bytes, platform};

const TICK: Duration = Duration::from_secs(15);
/// Above this gap between wall clock and monotonic clock, the machine counts as woken up.
const WAKE_THRESHOLD_SECS: i64 = 60;
const POWER_CACHE: Duration = Duration::from_secs(60);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(45);
const REMOTES_CACHE: Duration = Duration::from_secs(300);

/// Job key of the deletion of a plan's backups (plan names can't contain ':').
fn delete_key(plan: &str) -> String {
    format!("delete:{plan}")
}

struct Running {
    job_id: i64,
    kind: JobKind,
    target: String,
    trigger: Trigger,
    initial: bool,
    started_at: DateTime<Utc>,
    progress: SharedProgress,
    /// `true` stops this job (SIGINT to restic).
    cancel: watch::Sender<bool>,
    /// Cancelled on request (not by the agent shutting down).
    cancelling: bool,
}

impl Running {
    /// The job's progress. Steps come without a clock of their own (restic is silent during
    /// some of them), so their elapsed time is that of the job.
    fn current_progress(&self) -> Option<Progress> {
        let mut p = self.progress.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
        if p.step.is_some() {
            p.seconds_elapsed = (Utc::now() - self.started_at).num_seconds().max(0) as u64;
        }
        Some(p)
    }
}

struct Daemon {
    cfg: Arc<Loaded>,
    store: Arc<Store>,
    running: HashMap<String, Running>,
    queue: Vec<String>,
    /// Restores that haven't started yet (row ID in the store).
    restores: Vec<(i64, QueuedRestore)>,
    restore_seq: u64,
    /// Plans whose backups are to be deleted (row ID in the store); kept until done.
    deletions: Vec<(i64, Deletion)>,
    blocked: HashMap<String, String>,
    started_at: DateTime<Utc>,
    awake_since: DateTime<Utc>,
    clock: (DateTime<Utc>, Instant),
    power: Option<PowerInfo>,
    power_read_at: Option<Instant>,
    versions: (Option<String>, Option<String>),
    /// `true` once the agent shuts down: jobs stop without cleaning up.
    shutdown_tx: watch::Sender<bool>,
    done_tx: mpsc::UnboundedSender<JobRecord>,
    announcer: Option<Arc<Announcer>>,
    remotes: (Vec<String>, Option<Instant>),
    secrets_fp: String,
    last_contact: Arc<Mutex<Option<DateTime<Utc>>>>,
    identity: Arc<Mutex<Identity>>,
    /// Plans the agent has already sent its own mail about (until the next success).
    mailed: std::collections::HashSet<String>,
}

/// Runs the agent in the foreground (launchd/systemd).
pub async fn run(config_path: PathBuf) -> Result<()> {
    let cfg = Loaded::load(&config_path)?;
    restic::create_private_dir(&cfg.state_dir)?;
    restic::create_private_dir(&cfg.cache_dir())?;
    // No restic runs yet, so any unreadable cache is left over from a crash, and so is any rclone socket.
    restic::heal_cache_dir_logged(&cfg.cache_dir(), Duration::ZERO);
    restic::remove_stale_sockets(&cfg.tmp_dir());
    // Write the rclone.conf distributed by the server (in case it's missing, e.g. after a cleanup)
    if let Err(e) = cfg.sync_rclone() {
        tracing::error!("writing rclone.conf from the server: {e:#}");
    }

    // Bind the socket first: keeps a second instance from marking the
    // first one's running jobs as "interrupted".
    let listener = control::bind(&cfg.socket_path())?;
    let store = Arc::new(Store::open(&cfg.db_path())?);
    let now = Utc::now();
    for j in store.recover_running(now)? {
        tracing::warn!(job = j.id, plan = %j.plan, "Job was still running at the last shutdown – marked as interrupted");
        store.push_event(EventKind::JobFinished { job: j })?;
    }
    let pruned = store.prune_events(90, 50_000)?;
    if pruned > 0 {
        tracing::debug!(pruned, "deleted old events");
    }

    let versions = (restic::version(&cfg.restic).await, restic::version(&cfg.rclone).await);
    tracing::info!(
        node = %cfg.cfg.node_name,
        id = %cfg.cfg.node_id,
        restic = versions.0.as_deref().unwrap_or("?"),
        rclone = versions.1.as_deref().unwrap_or("?"),
        plans = cfg.cfg.plans.len(),
        "skytender agent {} started",
        skytender_proto::VERSION
    );
    if let Some(v) = versions.0.as_deref().and_then(skytender_proto::api::restic_version)
        && v < skytender_proto::api::MIN_RESTIC
    {
        tracing::error!(
            "restic {}.{} is too old – Skytender needs at least {}.{} (official binary from github.com/restic/restic/releases)",
            v.0,
            v.1,
            skytender_proto::api::MIN_RESTIC.0,
            skytender_proto::api::MIN_RESTIC.1
        );
    }
    store.push_event(EventKind::AgentStarted {
        version: skytender_proto::VERSION.into(),
        restic_version: versions.0.clone(),
        rclone_version: versions.1.clone(),
    })?;
    store.push_event(EventKind::ConfigLoaded { rev: cfg.cfg.rev, epoch: cfg.cfg.epoch, plans: cfg.cfg.plans.len() })?;

    let (ctl_tx, mut ctl_rx) = mpsc::channel(16);
    let socket_path = cfg.socket_path();
    tokio::spawn(control::serve(listener, ctl_tx.clone()));

    // Identity, agent API and mDNS
    skytender_pki::install_crypto_provider();
    let identity = Identity::load_or_create(&cfg.state_dir, &cfg.cfg.node_id)?;
    if let Some(code) = &identity.code {
        tracing::info!("Not paired – pairing code for the server UI: {code}");
    } else {
        tracing::info!(fleet = identity.fleet().unwrap_or_default(), "Paired");
    }
    let fleet = identity.fleet().unwrap_or_else(|| UNPAIRED.into());
    let tls = Arc::new(RwLock::new(identity.tls_mode()?));
    let identity = Arc::new(Mutex::new(identity));
    let mut announcer = None;
    let last_contact: Arc<Mutex<Option<DateTime<Utc>>>> = Default::default();
    if let Some(addr) = cfg.listen_addr()? {
        let l = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("binding agent API to {addr}"))?;
        let api = crate::api::ApiState::new(
            cfg.cfg.node_id.clone(),
            cfg.cfg.node_name.clone(),
            ctl_tx.clone(),
            store.clone(),
            identity.clone(),
            tls.clone(),
            last_contact.clone(),
            cfg.state_dir.clone(),
        );
        let src = tls.clone();
        let source: skytender_pki::net::TlsSource =
            Arc::new(move || src.read().unwrap_or_else(|e| e.into_inner()).clone());
        tokio::spawn(skytender_pki::net::serve(l, source, crate::api::router(api)));
        tracing::info!(%addr, "Agent API ready");
        if cfg.cfg.agent.mdns {
            let a = Announcement {
                id: cfg.cfg.node_id.clone(),
                name: cfg.cfg.node_name.clone(),
                version: skytender_proto::VERSION.into(),
                os: crate::api::os_name().into(),
                fleet,
                port: addr.port(),
            };
            match Announcer::start(a) {
                Ok(an) => announcer = Some(Arc::new(an)),
                Err(e) => tracing::warn!("mDNS announcement failed: {e:#}"),
            }
        }
    }
    let deletions = store.deletions()?;
    if !deletions.is_empty() {
        tracing::info!(count = deletions.len(), "Unfinished backup deletions – resuming");
    }
    let restores = store.restores()?;
    if !restores.is_empty() {
        tracing::info!(count = restores.len(), "Restores that were still waiting – resuming");
    }
    let (done_tx, mut done_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, _) = watch::channel(false);

    let mut d = Daemon {
        cfg: Arc::new(cfg),
        store,
        running: HashMap::new(),
        queue: Vec::new(),
        restores,
        restore_seq: 0,
        deletions,
        blocked: HashMap::new(),
        started_at: now,
        awake_since: now,
        clock: (now, Instant::now()),
        power: None,
        power_read_at: None,
        versions,
        shutdown_tx,
        done_tx,
        announcer,
        remotes: (Vec::new(), None),
        secrets_fp: String::new(),
        last_contact,
        identity,
        mailed: Default::default(),
    };

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sighup = signal(SignalKind::hangup())?;
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = tick.tick() => d.tick().await,
            Some(rec) = done_rx.recv() => {
                d.finished(rec);
                d.tick().await;
            }
            Some((req, reply)) = ctl_rx.recv() => {
                let resp = d.control(req).await;
                let _ = reply.send(resp);
            }
            _ = sighup.recv() => { d.reload(); }
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
        }
    }

    // Orderly shutdown: stop restic via SIGINT and wait for the results.
    tracing::info!(running = d.running.len(), "Agent shutting down");
    let _ = d.store.push_event(EventKind::AgentStopping);
    // Shutdown first: a job that sees its cancel signal must already know it isn't a user's cancel.
    let _ = d.shutdown_tx.send(true);
    for r in d.running.values() {
        let _ = r.cancel.send(true);
    }
    let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
    while !d.running.is_empty() {
        tokio::select! {
            Some(rec) = done_rx.recv() => d.finished(rec),
            _ = tokio::time::sleep_until(deadline) => {
                tracing::warn!("Jobs didn't finish in time – they'll be marked as interrupted on the next start");
                break;
            }
        }
    }
    if let Some(a) = &d.announcer {
        a.shutdown();
    }
    let _ = std::fs::remove_file(socket_path);
    Ok(())
}

impl Daemon {
    async fn tick(&mut self) {
        self.detect_wake();
        let now = Utc::now();
        let cfg = self.cfg.clone();
        let retry = cfg.retry_policy();

        // 1. Restores: right away, just not in parallel with maintenance on the same repo.
        let mut i = 0;
        while i < self.restores.len() {
            if self.maintenance_busy(&self.restores[i].1.target.name) {
                i += 1;
                continue;
            }
            let (id, r) = self.restores.remove(i);
            self.start_restore(r, now);
            if let Err(e) = self.store.remove_restore(id) {
                tracing::error!("removing the started restore from the queue: {e:#}");
            }
        }

        // 2. Deleting backups: needs the repo to itself, restores included.
        for d in self.deletions.clone().into_iter().map(|(_, d)| d) {
            let busy = self.running.values().any(|r| r.target == d.target.name)
                || self.running.contains_key(&delete_key(&d.plan));
            if d.not_before <= now && !busy && self.has_capacity() {
                self.start_deletion(&d, now);
            }
        }

        // 3. Manually requested tasks (ignore conditions).
        let mut i = 0;
        while i < self.queue.len() && self.has_capacity() {
            let Some(task) = cfg.task(&self.queue[i]).cloned() else {
                self.queue.remove(i);
                continue;
            };
            if self.repo_busy(&task.target) {
                i += 1;
                continue;
            }
            self.queue.remove(i);
            self.start(&task, Trigger::Manual, None, now);
        }

        // 4. Schedules (backups and maintenance).
        let mut power_fresh = false;
        for task in cfg.tasks.iter().filter(|t| t.enabled) {
            if self.running.contains_key(&task.key) || self.queue.contains(&task.key) {
                continue;
            }
            if task.kind == JobKind::Backup && self.deletion(&task.key, &task.target).is_some() {
                // The plan is on its way out: a backup now would only be left behind.
                self.blocked.insert(task.key.clone(), "waiting for its old backups to be deleted".into());
                continue;
            }
            let st = match self.store.plan_state(&task.key) {
                Ok(st) => st,
                Err(e) => {
                    tracing::error!(task = %task.key, "reading state: {e:#}");
                    continue;
                }
            };
            match task.schedule.evaluate(&st, now, retry) {
                Decision::Idle => {
                    self.blocked.remove(&task.key);
                }
                Decision::InitSlot(slot) => {
                    if let Err(e) = self.store.set_last_slot(&task.key, slot) {
                        tracing::error!(task = %task.key, "saving slot: {e:#}");
                    }
                }
                Decision::Due { trigger, slot } => {
                    if task.kind.is_maintenance() && !self.has_backup(&task.target) {
                        // Maintenance only once the repo exists; the slot counts as served
                        if let Some(slot) = slot {
                            let _ = self.store.set_last_slot(&task.key, slot);
                        }
                        self.blocked.insert(task.key.clone(), "waiting for the first backup".into());
                        continue;
                    }
                    if !self.has_capacity() || self.repo_busy(&task.target) {
                        self.blocked.insert(task.key.clone(), "waiting for a free job slot".into());
                        continue;
                    }
                    if !task.conditions.is_empty() && !power_fresh {
                        self.refresh_power(true).await;
                        power_fresh = true;
                    }
                    if let Some(why) = blocked_by(&task.conditions, self.power, self.awake_since, now) {
                        if !self.blocked.contains_key(&task.key) {
                            tracing::info!(task = %task.key, "due, waiting: {why}");
                        }
                        self.blocked.insert(task.key.clone(), why);
                        continue;
                    }
                    self.blocked.remove(&task.key);
                    self.start(task, trigger, slot, now);
                }
            }
        }
    }

    fn has_capacity(&self) -> bool {
        self.running.values().filter(|r| r.kind != JobKind::Restore).count() < self.cfg.cfg.agent.max_parallel_jobs
    }

    /// At most one backup/maintenance run per repo (repo = node + target).
    fn repo_busy(&self, target: &str) -> bool {
        self.running.values().any(|r| r.target == target && r.kind != JobKind::Restore)
    }

    /// Maintenance needs exclusive access (prune); restores wait for it. So does a cancelled
    /// backup, which prunes the data it uploaded.
    fn maintenance_busy(&self, target: &str) -> bool {
        self.running.values().any(|r| {
            r.target == target
                && (r.kind.is_maintenance() || r.kind == JobKind::Delete || (r.kind == JobKind::Backup && r.cancelling))
        })
    }

    /// Has this target had a successful backup run yet?
    fn has_backup(&self, target: &str) -> bool {
        self.cfg
            .cfg
            .plans
            .iter()
            .filter(|p| p.target == target)
            .any(|p| self.store.plan_state(&p.name).map(|s| s.last_success.is_some()).unwrap_or(false))
    }

    fn base_spec(
        &self,
        kind: JobKind,
        key: &str,
        target: &Target,
        trigger: Trigger,
        initial: bool,
        now: DateTime<Utc>,
    ) -> JobSpec {
        let cfg = &self.cfg;
        JobSpec {
            job_id: 0,
            kind,
            key: key.to_string(),
            plan: None,
            source: None,
            retention: vec![],
            restore: None,
            restore_dir: cfg.restore_dir.clone(),
            delete: None,
            target: target.clone(),
            trigger,
            initial,
            started_at: now,
            node_id: cfg.cfg.node_id.clone(),
            node_name: cfg.cfg.node_name.clone(),
            tools: cfg.tools(),
            password_file: cfg.password_file(target),
            state_dir: cfg.state_dir.clone(),
            secrets_dir: cfg.secrets_dir.clone(),
        }
    }

    fn start(&mut self, task: &Task, trigger: Trigger, slot: Option<DateTime<Utc>>, now: DateTime<Utc>) {
        let cfg = self.cfg.clone();
        let Some(target) = cfg.cfg.target(&task.target) else {
            tracing::error!(task = %task.key, "target missing");
            return;
        };
        let initial = task.kind == JobKind::Backup
            && self.store.plan_state(&task.key).map(|s| s.last_success.is_none()).unwrap_or(false);
        let mut spec = self.base_spec(task.kind, &task.key, target, trigger, initial, now);
        match task.kind {
            JobKind::Backup => {
                let Some(plan) = cfg.cfg.plan(&task.key) else { return };
                let Some(source) = cfg.cfg.source(&plan.source) else {
                    tracing::error!(plan = %plan.name, "source missing");
                    return;
                };
                spec.plan = Some(plan.clone());
                spec.source = Some(source.clone());
            }
            JobKind::Prune => {
                spec.retention = cfg
                    .cfg
                    .plans
                    .iter()
                    .filter(|p| p.target == task.target)
                    .map(|p| (p.name.clone(), p.retention.clone()))
                    .collect();
            }
            JobKind::Check | JobKind::Verify | JobKind::Restore | JobKind::Delete => {}
        }
        self.launch(spec, slot);
    }

    fn start_restore(&mut self, r: QueuedRestore, now: DateTime<Utc>) {
        self.restore_seq += 1;
        let key = format!("restore:{}", self.restore_seq);
        let mut spec = self.base_spec(JobKind::Restore, &key, &r.target, Trigger::Manual, false, now);
        spec.restore = Some(r.request);
        self.launch(spec, None);
    }

    fn deletion(&self, plan: &str, target: &str) -> Option<usize> {
        self.deletions.iter().position(|(_, d)| d.plan == plan && d.target.name == target)
    }

    /// Accepts the deletion of all backups of a plan. A running or queued backup of the plan
    /// is stopped: the job would otherwise have to wait for it just to delete its snapshot.
    fn delete_backups(&mut self, plan: String, target: &str) -> Response {
        let Some(t) = self.cfg.cfg.target(target).cloned() else {
            return Response::err(format!("unknown target '{target}'"));
        };
        if self.deletion(&plan, target).is_some() {
            return Response::ok(format!("the backups of {plan} on {target} are already being deleted"));
        }
        if self.running.get(&plan).is_some_and(|r| r.kind == JobKind::Backup && r.target == target)
            || self.queue.contains(&plan)
        {
            self.cancel(None, Some(plan.clone()));
        }
        let now = Utc::now();
        let d = Deletion { plan: plan.clone(), target: t, requested_at: now, not_before: now, failures: 0 };
        match self.store.add_deletion(&d) {
            Ok(id) => self.deletions.push((id, d)),
            Err(e) => return Response::err(format!("saving the request: {e:#}")),
        }
        Response::ok(format!("the backups of {plan} on {target} are being deleted"))
    }

    fn start_deletion(&mut self, d: &Deletion, now: DateTime<Utc>) {
        let mut spec = self.base_spec(JobKind::Delete, &delete_key(&d.plan), &d.target, Trigger::Manual, false, now);
        spec.delete = Some((d.plan.clone(), d.requested_at));
        self.launch(spec, None);
    }

    /// Keeps or drops the request after its job: a failure is retried like a backup, an agent
    /// shutdown resumes on the next start, anything else is done.
    fn deletion_finished(&mut self, rec: &mut JobRecord) {
        let Some(i) =
            self.deletions.iter().position(|(_, d)| delete_key(&d.plan) == rec.plan && d.target.name == rec.target)
        else {
            return;
        };
        let agent = &self.cfg.cfg.agent;
        let (id, d) = &mut self.deletions[i];
        let saved = match rec.status {
            JobStatus::Interrupted => return,
            JobStatus::Failed if d.failures < agent.max_retries => {
                d.failures += 1;
                d.not_before = Utc::now()
                    + chrono::TimeDelta::from_std(agent.retry_delay).unwrap_or(chrono::TimeDelta::minutes(30));
                let wait = humantime::format_duration(agent.retry_delay);
                rec.error = Some(format!("{} – next attempt in {wait}", rec.error.as_deref().unwrap_or("failed")));
                self.store.update_deletion(*id, d)
            }
            _ => {
                if rec.status == JobStatus::Failed {
                    rec.gave_up = true;
                    rec.error = Some(format!(
                        "{} – giving up. To try again, create the plan {} on {} again and delete it with its backups",
                        rec.error.as_deref().unwrap_or("failed"),
                        d.plan,
                        d.target.name
                    ));
                }
                if rec.status == JobStatus::Success
                    && let Err(e) = self.store.reset_plan_state(&d.plan, d.requested_at)
                {
                    tracing::error!(plan = %d.plan, "resetting the plan state: {e:#}");
                }
                let r = self.store.remove_deletion(*id);
                self.deletions.remove(i);
                r
            }
        };
        if let Err(e) = saved {
            tracing::error!(task = %rec.plan, "saving the deletion: {e:#}");
        }
    }

    /// Create the job, write the event, start the task.
    fn launch(&mut self, mut spec: JobSpec, slot: Option<DateTime<Utc>>) {
        let (kind, key, target, trigger, initial, now) =
            (spec.kind, spec.key.clone(), spec.target.name.clone(), spec.trigger, spec.initial, spec.started_at);
        let job_id = match self.store.job_started(kind, &key, &target, trigger, initial, now, slot) {
            Ok(id) => id,
            Err(e) => {
                tracing::error!(task = %key, "creating job: {e:#}");
                return;
            }
        };
        spec.job_id = job_id;
        let _ = self.store.push_event(EventKind::JobStarted {
            job_id,
            job_kind: kind,
            plan: key.clone(),
            target: target.clone(),
            trigger,
            initial,
        });
        tracing::info!(job = job_id, kind = %kind, task = %key, target = %target, %trigger, initial, "Job starting");
        let progress: SharedProgress = Default::default();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let stop = job::Stop { cancel: cancel_rx, shutdown: self.shutdown_tx.subscribe() };
        let (store, prog, done) = (self.store.clone(), progress.clone(), self.done_tx.clone());
        tokio::spawn(async move {
            let fallback = spec.clone();
            let rec = match tokio::spawn(job::run_job(spec, store, prog, stop)).await {
                Ok(rec) => rec,
                Err(e) => fallback.record(JobStatus::Failed, Some(format!("internal error: {e}"))),
            };
            let _ = done.send(rec);
        });
        self.running.insert(
            key,
            Running {
                job_id,
                kind,
                target,
                trigger,
                initial,
                started_at: now,
                progress,
                cancel: cancel_tx,
                cancelling: false,
            },
        );
    }

    fn finished(&mut self, mut rec: JobRecord) {
        self.running.remove(&rec.plan);
        if rec.kind == JobKind::Delete {
            self.deletion_finished(&mut rec);
        }
        if let Err(e) = self.store.job_finished(&rec) {
            tracing::error!(job = rec.id, "saving job result: {e:#}");
        }
        self.remotes.1 = None; // recompute the secrets fingerprint (new repo password?)
        self.mail_fallback(&rec);
        let mbit = rec.upload_mbit_s().map(|m| format!("{m:.0} Mbit/s")).unwrap_or_else(|| "-".into());
        let added = rec.data_added_packed.or(rec.data_added).map(fmt_bytes).unwrap_or_else(|| "-".into());
        if rec.kind != JobKind::Backup {
            let detail = rec.detail.as_deref().unwrap_or("-");
            match rec.status {
                JobStatus::Success | JobStatus::Warning => {
                    tracing::info!(job = rec.id, kind = %rec.kind, task = %rec.plan, %detail, "{} finished", rec.kind.label())
                }
                JobStatus::Cancelled => {
                    tracing::info!(job = rec.id, kind = %rec.kind, task = %rec.plan, "{} cancelled", rec.kind.label())
                }
                _ => tracing::warn!(
                    job = rec.id,
                    kind = %rec.kind,
                    task = %rec.plan,
                    status = %rec.status,
                    error = rec.error.as_deref().unwrap_or("-"),
                    "{} did not succeed",
                    rec.kind.label()
                ),
            }
            let _ = self.store.push_event(EventKind::JobFinished { job: rec });
            return;
        }
        match rec.status {
            JobStatus::Success | JobStatus::Warning => tracing::info!(
                job = rec.id,
                plan = %rec.plan,
                status = %rec.status,
                snapshot = rec.snapshot_id.as_deref().unwrap_or("-"),
                files_new = rec.files_new.unwrap_or(0),
                uploaded = %added,
                throughput = %mbit,
                retries = rec.retries,
                "Backup finished"
            ),
            JobStatus::Cancelled => tracing::info!(
                job = rec.id,
                plan = %rec.plan,
                detail = rec.detail.as_deref().unwrap_or("-"),
                error = rec.error.as_deref().unwrap_or("-"),
                "Backup cancelled"
            ),
            _ => tracing::warn!(
                job = rec.id,
                plan = %rec.plan,
                status = %rec.status,
                error = rec.error.as_deref().unwrap_or("-"),
                "Backup did not succeed"
            ),
        }
        let _ = self.store.push_event(EventKind::JobFinished { job: rec });
    }

    /// Cancels a running job (by ID or task key) or drops a queued plan from the queue.
    fn cancel(&mut self, job_id: Option<i64>, plan: Option<String>) -> Response {
        let found = self.running.iter_mut().find(|(key, r)| match (job_id, plan.as_deref()) {
            (Some(id), _) => r.job_id == id,
            (None, Some(p)) => key.as_str() == p,
            (None, None) => false,
        });
        if let Some((key, r)) = found {
            let what = if r.kind == JobKind::Backup {
                format!("Backup {key}")
            } else {
                format!("{} {}", r.kind.label(), r.target)
            };
            if r.cancelling {
                return Response::ok(format!("{what} is already being cancelled"));
            }
            r.cancelling = true;
            let _ = r.cancel.send(true);
            tracing::info!(job = r.job_id, task = %key, "Cancellation requested");
            let msg = if r.kind == JobKind::Backup {
                format!("{what}: cancelling – the data uploaded so far is removed from {}", r.target)
            } else {
                format!("{what}: cancelling")
            };
            return Response::ok(msg);
        }
        if job_id.is_none()
            && let Some(p) = plan.as_deref()
            && let Some(i) = self.queue.iter().position(|q| q == p)
        {
            self.queue.remove(i);
            return Response::ok(format!("{p}: removed from the queue"));
        }
        Response::err(match (job_id, plan) {
            (Some(id), _) => format!("job {id} is not running"),
            (None, Some(p)) => format!("{p}: not running"),
            (None, None) => "nothing to cancel: name a plan or a job".into(),
        })
    }

    /// Fallback: if no server has made a request for `fallback_mail_after` and a plan
    /// keeps failing, the agent sends a mail itself (once per failure streak).
    fn mail_fallback(&mut self, rec: &JobRecord) {
        if rec.status.is_ok() {
            self.mailed.remove(&rec.plan);
            return;
        }
        if rec.status != JobStatus::Failed
            || matches!(rec.kind, JobKind::Restore | JobKind::Delete)
            || self.mailed.contains(&rec.plan)
        {
            return;
        }
        let Some(smtp) = self.cfg.smtp.clone().filter(|s| s.configured()) else { return };
        let failures = self.store.plan_state(&rec.plan).map(|s| s.consecutive_failures).unwrap_or(0);
        if failures < 2 {
            return;
        }
        let limit = chrono::TimeDelta::from_std(self.cfg.fallback_mail_after).unwrap_or(chrono::TimeDelta::MAX);
        let since = (*self.last_contact.lock().unwrap_or_else(|e| e.into_inner())).unwrap_or(self.started_at);
        let silent = Utc::now() - since;
        if silent < limit {
            return; // the server takes care of it
        }
        self.mailed.insert(rec.plan.clone());
        let node = self.cfg.cfg.node_name.clone();
        let subject = format!("[Skytender] PROBLEM: {} on {node} is failing (reported by the agent)", rec.plan);
        let duration = if silent.num_minutes() < 120 {
            format!("{} min", silent.num_minutes())
        } else {
            format!("{} h", silent.num_hours())
        };
        let body = format!(
            "The agent on {node} hasn't reached an active Skytender server for {duration}, so it's reporting this itself.\n\n\
             Plan: {}\nTarget: {}\nConsecutive failures: {failures}\nLast error: {}\n",
            rec.plan,
            rec.target,
            rec.error.as_deref().unwrap_or("-")
        );
        tracing::warn!(plan = %rec.plan, "No active server for {duration} – sending fallback mail");
        tokio::spawn(async move {
            if let Err(e) = crate::mail::send(&smtp, &subject, &body).await {
                tracing::warn!("Fallback mail not sent: {e:#}");
            }
        });
    }

    /// Detects sleep: `Instant` stands still while asleep (macOS: UPTIME_RAW,
    /// Linux: CLOCK_MONOTONIC), while the wall clock keeps running.
    fn detect_wake(&mut self) {
        let (wall, mono) = (Utc::now(), Instant::now());
        let dw = (wall - self.clock.0).num_seconds();
        let dm = mono.duration_since(self.clock.1).as_secs() as i64;
        self.clock = (wall, mono);
        let slept = dw - dm;
        if slept > WAKE_THRESHOLD_SECS {
            tracing::info!(slept_secs = slept, "Sleep detected – machine is awake again");
            self.awake_since = wall;
            self.power_read_at = None;
            let _ = self.store.push_event(EventKind::Woke { slept_secs: slept as u64 });
        }
    }

    async fn refresh_power(&mut self, force: bool) {
        let stale = self.power_read_at.is_none_or(|t| t.elapsed() > POWER_CACHE);
        if force || stale {
            self.power = platform::power_info().await;
            self.power_read_at = Some(Instant::now());
        }
    }

    fn reload(&mut self) -> Response {
        match Loaded::load(&self.cfg.path) {
            Ok(new) => {
                if let Err(e) = new.sync_rclone() {
                    tracing::error!("writing rclone.conf from the server: {e:#}");
                }
                if new.state_dir != self.cfg.state_dir {
                    tracing::warn!("state_dir changed – takes effect only after a restart");
                }
                let msg = format!("Configuration reloaded ({} plans)", new.cfg.plans.len());
                tracing::info!("{msg}");
                let _ = self.store.push_event(EventKind::ConfigLoaded {
                    rev: new.cfg.rev,
                    epoch: new.cfg.epoch,
                    plans: new.cfg.plans.len(),
                });
                self.cfg = Arc::new(new);
                self.blocked.clear();
                // rclone.conf may be new → re-detect remotes on the next status
                self.remotes.1 = None;
                Response::ok(msg)
            }
            Err(e) => {
                let msg = format!("{e:#}");
                tracing::error!("New configuration rejected, keeping the old one: {msg}");
                let _ = self.store.push_event(EventKind::ConfigRejected { error: msg.clone() });
                Response::err(msg)
            }
        }
    }

    async fn control(&mut self, req: Request) -> Response {
        match req {
            Request::Status => {
                self.refresh_power(false).await;
                Response { ok: true, status: Some(self.status()), ..Default::default() }
            }
            Request::Reload => {
                let r = self.reload();
                self.tick().await;
                r
            }
            Request::NodeStatus => {
                self.refresh_power(false).await;
                let node = self.node_status().await;
                Response { ok: true, node: Some(Box::new(node)), ..Default::default() }
            }
            Request::ApplyConfig { config } => {
                let r = self.apply_config(*config);
                if r.ok {
                    self.tick().await;
                }
                r
            }
            Request::Paired { fleet } => {
                let _ = self.store.push_event(EventKind::Paired { fleet: fleet.clone() });
                if let Some(a) = &self.announcer
                    && let Err(e) = a.update(|x| x.fleet = fleet.clone())
                {
                    tracing::warn!("mDNS update: {e:#}");
                }
                Response::ok("ok")
            }
            Request::RunNow { plans } => {
                let mut msgs = Vec::new();
                let mut ok = true;
                for name in plans {
                    if self.cfg.task(&name).is_none() {
                        msgs.push(format!("{name}: unknown plan"));
                        ok = false;
                    } else if self.running.contains_key(&name) {
                        msgs.push(format!("{name}: already running"));
                    } else if self.queue.contains(&name) {
                        msgs.push(format!("{name}: already queued"));
                    } else {
                        self.queue.push(name.clone());
                        msgs.push(format!("{name}: queued"));
                    }
                }
                self.tick().await;
                for m in msgs.iter_mut() {
                    let name = m.rsplit_once(": ").map(|x| x.0).unwrap_or_default().to_string();
                    if m.ends_with("queued") && self.running.contains_key(&name) {
                        *m = format!("{name}: started");
                    }
                }
                Response { ok, message: Some(msgs.join("\n")), ..Default::default() }
            }
            Request::Cancel { job_id, plan } => self.cancel(job_id, plan),
            Request::Restore { request } => {
                let Some(target) = self.cfg.cfg.target(&request.target).cloned() else {
                    return Response::err(format!("unknown target '{}'", request.target));
                };
                let dest = request.destination.clone().filter(|d| !d.trim().is_empty()).unwrap_or_else(|| {
                    job::default_restore_dest(&self.cfg.restore_dir, &request.snapshot).display().to_string()
                });
                let mut request = *request;
                request.destination = Some(dest.clone());
                let name = target.name.clone();
                let r = QueuedRestore { request, target, requested_at: Utc::now() };
                let id = match self.store.add_restore(&r) {
                    Ok(id) => id,
                    Err(e) => return Response::err(format!("saving the request: {e:#}")),
                };
                self.restores.push((id, r));
                self.tick().await;
                Response::ok(if self.restores.iter().any(|(i, _)| *i == id) {
                    format!("Restore to {dest} is waiting: it starts as soon as the maintenance on {name} is finished")
                } else {
                    format!("Restore to {dest} started")
                })
            }
            Request::DeleteBackups { plan, target } => {
                let r = self.delete_backups(plan, &target);
                self.tick().await;
                r
            }
            Request::RcloneTokens { tokens } => {
                let n = tokens.len();
                match config::store_rclone_tokens(&self.cfg.state_dir, self.cfg.managed_rclone.as_deref(), &tokens) {
                    Ok(()) => {
                        tracing::info!(remotes = n, "Accepted OAuth tokens from the server");
                        Response::ok(format!("{n} token(s) accepted"))
                    }
                    Err(e) => Response::err(format!("storing tokens: {e:#}")),
                }
            }
            Request::Secrets => {
                let s = crate::secrets::collect(&self.cfg).await;
                Response { ok: true, secrets: Some(Box::new(s)), ..Default::default() }
            }
            Request::RepoAccess { target } => match self.cfg.cfg.target(&target) {
                Some(t) => Response {
                    ok: true,
                    repo: Some(Box::new(control::RepoAccess { tools: self.cfg.tools(), repo: self.cfg.repo(t) })),
                    ..Default::default()
                },
                None => Response::err(format!("unknown target '{target}'")),
            },
        }
    }

    /// Applies a configuration pushed by the server.
    /// Fencing: only a higher epoch, or the same epoch with a higher revision.
    fn apply_config(&mut self, m: ManagedConfig) -> Response {
        let state_dir = self.cfg.state_dir.clone();
        let seen = config::read_seen_epoch(&state_dir).max(self.cfg.cfg.epoch);
        let cur_rev = if self.cfg.managed { self.cfg.cfg.rev } else { 0 };
        let conflict = |msg: String| Response {
            ok: false,
            message: Some(msg.clone()),
            kind: Some(ErrorKind::Conflict),
            conflict: Some(ConfigConflict { message: msg, epoch: self.cfg.cfg.epoch, rev: cur_rev, seen_epoch: seen }),
            ..Default::default()
        };
        if m.epoch < seen {
            tracing::warn!(epoch = m.epoch, seen, "Rejected configuration from a stale epoch");
            return conflict(format!("epoch {} is stale (known: {seen})", m.epoch));
        }
        if m.epoch == seen && self.cfg.managed && m.rev < cur_rev {
            return conflict(format!("revision {} is older than {cur_rev}", m.rev));
        }
        if m.epoch == seen && self.cfg.managed && m.rev == cur_rev && self.cfg.managed_config() == m {
            return Response::ok(format!("unchanged (rev {cur_rev})"));
        }
        let new = match Loaded::assemble(self.cfg.base.clone(), Some(&m), &self.cfg.path) {
            Ok(n) => n,
            Err(e) => {
                let msg = format!("{e:#}");
                let _ = self.store.push_event(EventKind::ConfigRejected { error: msg.clone() });
                return Response {
                    ok: false,
                    message: Some(msg),
                    kind: Some(ErrorKind::Invalid),
                    ..Default::default()
                };
            }
        };
        let rclone_changed = match new.sync_rclone() {
            Ok(c) => c,
            Err(e) => return Response::err(format!("writing rclone.conf: {e:#}")),
        };
        if let Err(e) =
            config::write_managed(&state_dir, &m).and_then(|_| config::write_seen_epoch(&state_dir, m.epoch))
        {
            return Response::err(format!("saving configuration: {e:#}"));
        }
        if rclone_changed {
            match &new.rclone_config {
                Some(p) if new.managed_rclone.is_some() => {
                    tracing::info!("Accepted rclone.conf from the server: {}", p.display())
                }
                _ => tracing::info!("Central rclone.conf removed – the local rclone config applies again"),
            }
        }
        tracing::info!(epoch = m.epoch, rev = m.rev, plans = m.plans.len(), "Accepted configuration from the server");
        let _ = self.store.push_event(EventKind::ConfigLoaded { rev: m.rev, epoch: m.epoch, plans: m.plans.len() });
        self.cfg = Arc::new(new);
        self.blocked.clear();
        self.remotes.1 = None;
        Response::ok(format!("applied (epoch {}, rev {})", m.epoch, m.rev))
    }

    async fn node_status(&mut self) -> NodeStatus {
        if self.remotes.1.is_none_or(|t| t.elapsed() > REMOTES_CACHE) {
            self.remotes =
                (restic::list_remotes(&self.cfg.rclone, self.cfg.rclone_config.as_deref()).await, Some(Instant::now()));
            self.secrets_fp = crate::secrets::fingerprint(&crate::secrets::collect(&self.cfg).await);
        }
        NodeStatus {
            agent: self.status(),
            managed: self.cfg.managed,
            // without the rclone.conf contents (secrets) – only its checksum
            config: ManagedConfig { rclone_config: None, ..self.cfg.managed_config() },
            rclone_config_sha256: self.cfg.managed_rclone.as_deref().map(config::rclone_sha256),
            rclone_tokens: Some(config::rclone_tokens_digest(&config::read_rclone_tokens(&self.cfg.state_dir))),
            remotes: self.remotes.0.clone(),
            last_event_seq: self.store.max_event_seq().unwrap_or(0),
            event_log_id: self.store.event_log_id().unwrap_or_default(),
            seen_epoch: config::read_seen_epoch(&self.cfg.state_dir),
            secrets_fingerprint: self.secrets_fp.clone(),
            cert_not_after: self.identity.lock().unwrap_or_else(|e| e.into_inner()).cert_not_after(),
            deletes_backups: true,
        }
    }

    fn status(&self) -> AgentStatus {
        let now = Utc::now();
        let retry = self.cfg.retry_policy();
        let plans = self
            .cfg
            .tasks
            .iter()
            .map(|t| {
                let st = self.store.plan_state(&t.key).unwrap_or_default();
                let next_due = if t.enabled && !self.running.contains_key(&t.key) {
                    t.schedule.next_due(&st, now, retry)
                } else {
                    None
                };
                let source = self.cfg.cfg.plan(&t.key).map(|p| p.source.clone()).unwrap_or_default();
                PlanStatus {
                    kind: t.kind,
                    name: t.key.clone(),
                    source,
                    target: t.target.clone(),
                    enabled: t.enabled,
                    schedule: t.describe.clone(),
                    last_success: st.last_success,
                    last_attempt: st.last_attempt,
                    last_status: st.last_status,
                    consecutive_failures: st.consecutive_failures,
                    next_due,
                    blocked_by: self.blocked.get(&t.key).cloned(),
                    queued: self.queue.contains(&t.key),
                }
            })
            .collect();
        let mut running: Vec<RunningJob> = self
            .running
            .iter()
            .map(|(plan, r)| RunningJob {
                job_id: r.job_id,
                kind: r.kind,
                plan: plan.clone(),
                target: r.target.clone(),
                trigger: r.trigger,
                initial: r.initial,
                started_at: r.started_at,
                progress: r.current_progress(),
                cancelling: r.cancelling,
            })
            .collect();
        running.sort_by_key(|r| r.job_id);
        AgentStatus {
            node_id: self.cfg.cfg.node_id.clone(),
            node_name: self.cfg.cfg.node_name.clone(),
            version: skytender_proto::VERSION.into(),
            restic_version: self.versions.0.clone(),
            rclone_version: self.versions.1.clone(),
            rev: self.cfg.cfg.rev,
            epoch: self.cfg.cfg.epoch,
            started_at: self.started_at,
            awake_since: self.awake_since,
            power: self.power,
            running,
            plans,
            waiting_restores: self
                .restores
                .iter()
                .map(|(_, r)| WaitingRestore {
                    target: r.target.name.clone(),
                    snapshot: r.request.snapshot.clone(),
                    destination: r.request.destination.clone().unwrap_or_default(),
                    requested_at: r.requested_at,
                })
                .collect(),
        }
    }
}

/// For `skytender agent check`: load the configuration and check the tools.
pub async fn tool_versions(cfg: &Loaded) -> (Option<String>, Option<String>) {
    (restic::version(&cfg.restic).await, restic::version(&cfg.rclone).await)
}

/// Opens the database of a (possibly running) agent.
pub fn open_store(state_dir: &std::path::Path) -> Result<Store> {
    let db = crate::config::db_in(state_dir);
    if !db.exists() {
        anyhow::bail!("{} does not exist (agent never started? permissions? sudo?)", db.display());
    }
    Store::open(&db).context("opening agent database (permissions? sudo?)")
}
