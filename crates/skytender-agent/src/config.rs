//! Loading, validating and creating the agent configuration.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use skytender_proto::api::{ManagedConfig, ManagedSettings};
use skytender_proto::config::{AgentConfig, Conditions, PACK_SIZES_MIB, Plan, READ_CONCURRENCY, Schedule, Target};
use skytender_proto::status::JobKind;

use crate::schedule::{CompiledSchedule, RetryPolicy};

/// Default config path (override with `--config` or `SKYTENDER_CONFIG`).
pub fn default_config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("SKYTENDER_CONFIG") {
        return PathBuf::from(p);
    }
    if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/skytender/agent.toml")
    } else {
        PathBuf::from("/etc/skytender/agent.toml")
    }
}

fn default_state_dir(config_dir: &Path) -> PathBuf {
    if config_dir == Path::new("/etc/skytender") {
        PathBuf::from("/var/lib/skytender")
    } else {
        config_dir.join("state")
    }
}

pub fn db_in(state_dir: &Path) -> PathBuf {
    state_dir.join("agent.db")
}

pub fn socket_in(state_dir: &Path) -> PathBuf {
    state_dir.join("agent.sock")
}

/// Determine the state directory without full validation, so that
/// `status`/`reload` still work while the file is broken
/// (the running agent keeps using the old configuration).
pub fn state_dir_lenient(path: &Path) -> Result<PathBuf> {
    let text = fs::read_to_string(path).with_context(|| format!("reading configuration {}", path.display()))?;
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path.parent().unwrap_or(Path::new("/"));
    let explicit = toml::from_str::<toml::Table>(&text)
        .ok()
        .and_then(|t| t.get("agent")?.get("state_dir")?.as_str().map(PathBuf::from));
    Ok(match explicit {
        Some(p) if p.is_absolute() => p,
        Some(p) => dir.join(p),
        None => default_state_dir(dir),
    })
}

/// Configuration pushed by the server (overrides targets, sources, plans).
pub fn managed_path(state_dir: &Path) -> PathBuf {
    state_dir.join("managed.json")
}

pub fn read_managed(state_dir: &Path) -> Result<Option<ManagedConfig>> {
    let p = managed_path(state_dir);
    match fs::read(&p) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b).with_context(|| format!("{} is corrupt", p.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Write atomically (tmp + rename), mode 0600.
pub fn write_private_file(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

pub fn write_managed(state_dir: &Path, m: &ManagedConfig) -> Result<()> {
    write_private_file(&managed_path(state_dir), &serde_json::to_vec_pretty(m)?)
}

/// rclone config distributed by the server (used by restic/rclone and
/// updated by rclone itself, e.g. when OAuth tokens are refreshed).
pub fn managed_rclone_path(state_dir: &Path) -> PathBuf {
    state_dir.join("rclone.conf")
}

/// SHA-256 of the rclone.conf last accepted from the server.
fn managed_rclone_hash_path(state_dir: &Path) -> PathBuf {
    state_dir.join("rclone.conf.sha256")
}

pub fn rclone_sha256(content: &str) -> String {
    hex::encode(skytender_pki::fingerprint(content.as_bytes()))
}

/// OAuth tokens refreshed centrally by the server (remote → token JSON without refresh token).
fn rclone_tokens_path(state_dir: &Path) -> PathBuf {
    state_dir.join("rclone-tokens.json")
}

pub fn read_rclone_tokens(state_dir: &Path) -> BTreeMap<String, String> {
    fs::read(rclone_tokens_path(state_dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Checksums of the tokens held (for `NodeStatus::rclone_tokens`).
pub fn rclone_tokens_digest(tokens: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    tokens.iter().map(|(k, v)| (k.clone(), rclone_sha256(v))).collect()
}

/// Expired central token for `remote` → a readable message (rclone itself would
/// suggest `rclone config reconnect`, which doesn't help here: the token comes from the server).
pub fn expired_central_token(rclone_config: Option<&Path>, remote: &str) -> Option<String> {
    let dir = rclone_config?.parent()?;
    let tokens = read_rclone_tokens(dir);
    let v: serde_json::Value = serde_json::from_str(tokens.get(remote)?).ok()?;
    let until = chrono::DateTime::parse_from_rfc3339(v.get("expiry")?.as_str()?).ok()?;
    (until < chrono::Utc::now()).then(|| {
        format!(
            "No valid token for rclone remote '{remote}': the Skytender server refreshes it centrally and the last one \
             expired at {}. Is the server unreachable? Backups resume as soon as it reaches the node again – \
             don't run `rclone config reconnect` on the node.",
            until.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M")
        )
    })
}

/// Inserts the centrally refreshed tokens into the server version of rclone.conf:
/// `token = …` in every section that has a token **and** no `token` line of its own
/// in the server version (the server strips that line for exactly those remotes
/// whose refresh token it manages itself).
pub fn render_managed_rclone(content: &str, tokens: &BTreeMap<String, String>) -> String {
    // Sections: (name, lines including the header)
    let mut sections: Vec<(Option<String>, Vec<&str>)> = vec![(None, Vec::new())];
    for line in content.lines() {
        let t = line.trim();
        if let Some(name) = t.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            sections.push((Some(name.trim().to_string()), vec![line]));
        } else if let Some(last) = sections.last_mut() {
            last.1.push(line);
        }
    }
    let has_token = |lines: &[&str]| lines.iter().any(|l| l.split_once('=').is_some_and(|(k, _)| k.trim() == "token"));
    let mut out = String::with_capacity(content.len() + 512);
    for (name, lines) in &sections {
        let token = name.as_ref().and_then(|n| tokens.get(n)).filter(|_| !has_token(lines));
        // Insert the token after the section's last non-empty line
        let insert_after = lines.iter().rposition(|l| !l.trim().is_empty());
        for (i, l) in lines.iter().enumerate() {
            out.push_str(l);
            out.push('\n');
            if let Some(tok) = token
                && Some(i) == insert_after
            {
                out.push_str("token = ");
                out.push_str(tok.trim());
                out.push('\n');
            }
        }
    }
    out
}

/// Syncs `<state_dir>/rclone.conf` with the server version. Only writes if the
/// server version changed or the file is missing; centrally refreshed tokens
/// (see [`store_rclone_tokens`]) are inserted along the way. `None` removes the
/// file, checksum and tokens. Returns `true` if anything changed.
pub fn sync_managed_rclone(state_dir: &Path, content: Option<&str>) -> Result<bool> {
    let (file, hash_file) = (managed_rclone_path(state_dir), managed_rclone_hash_path(state_dir));
    let Some(content) = content else {
        let mut changed = false;
        for p in [&file, &hash_file, &rclone_tokens_path(state_dir)] {
            match fs::remove_file(p) {
                Ok(()) => changed = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("deleting {}", p.display())),
            }
        }
        return Ok(changed);
    };
    let want = rclone_sha256(content);
    let have = fs::read_to_string(&hash_file).ok().map(|s| s.trim().to_string());
    if have.as_deref() == Some(want.as_str()) && file.exists() {
        return Ok(false);
    }
    let text = render_managed_rclone(content, &read_rclone_tokens(state_dir));
    write_private_file(&file, text.as_bytes())?;
    write_private_file(&hash_file, want.as_bytes())?;
    Ok(true)
}

/// Accepts the tokens pushed by the server (fully replacing the previous ones) and
/// rewrites rclone.conf if a central one exists. A running rclone picks up the
/// new token from the file once its own has expired.
pub fn store_rclone_tokens(state_dir: &Path, content: Option<&str>, tokens: &BTreeMap<String, String>) -> Result<()> {
    write_private_file(&rclone_tokens_path(state_dir), &serde_json::to_vec_pretty(tokens)?)?;
    if let Some(content) = content {
        let file = managed_rclone_path(state_dir);
        let text = render_managed_rclone(content, tokens);
        if fs::read_to_string(&file).ok().as_deref() != Some(text.as_str()) {
            write_private_file(&file, text.as_bytes())?;
            write_private_file(&managed_rclone_hash_path(state_dir), rclone_sha256(content).as_bytes())?;
        }
    }
    Ok(())
}

/// Highest epoch ever accepted (fencing against old servers coming back).
pub fn read_seen_epoch(state_dir: &Path) -> u64 {
    fs::read_to_string(state_dir.join("epoch")).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

pub fn write_seen_epoch(state_dir: &Path, epoch: u64) -> Result<()> {
    write_private_file(&state_dir.join("epoch"), epoch.to_string().as_bytes())
}

/// Local base + the parts managed by the server.
pub fn overlay(mut base: AgentConfig, m: &ManagedConfig) -> AgentConfig {
    base.rev = m.rev;
    base.epoch = m.epoch;
    base.agent.max_parallel_jobs = m.settings.max_parallel_jobs;
    base.agent.retry_delay = m.settings.retry_delay;
    base.agent.max_retries = m.settings.max_retries;
    base.targets = m.targets.clone();
    base.sources = m.sources.clone();
    base.plans = m.plans.clone();
    base
}

fn state_dir_of(cfg: &AgentConfig, config_dir: &Path) -> PathBuf {
    match cfg.agent.state_dir.as_deref() {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => config_dir.join(p),
        None => default_state_dir(config_dir),
    }
}

/// A schedulable task: a plan's backup or a repo's maintenance.
#[derive(Clone, Debug)]
pub struct Task {
    /// Plan name, or `prune:<target>`, `check:<target>`, `verify:<target>`.
    pub key: String,
    pub kind: JobKind,
    pub target: String,
    pub schedule: CompiledSchedule,
    pub describe: String,
    pub conditions: Conditions,
    pub enabled: bool,
}

fn compile_cron(expr: &str) -> std::result::Result<CompiledSchedule, String> {
    CompiledSchedule::compile(&Schedule { cron: Some(expr.to_string()), every: None, window: None })
}

/// Tasks from the configuration: all plans plus maintenance for each target in use.
/// Maintenance adopts the strictest conditions of the active plans on that target.
fn build_tasks(cfg: &AgentConfig, schedules: &HashMap<String, CompiledSchedule>) -> Vec<Task> {
    let mut tasks: Vec<Task> = cfg
        .plans
        .iter()
        .filter_map(|p| {
            Some(Task {
                key: p.name.clone(),
                kind: JobKind::Backup,
                target: p.target.clone(),
                schedule: schedules.get(&p.name)?.clone(),
                describe: p.schedule.describe(),
                conditions: p.conditions.clone(),
                enabled: p.enabled,
            })
        })
        .collect();
    for t in &cfg.targets {
        let users: Vec<&Plan> = cfg.plans.iter().filter(|p| p.enabled && p.target == t.name).collect();
        if users.is_empty() {
            continue;
        }
        let conditions = Conditions {
            ac_only: users.iter().any(|p| p.conditions.ac_only),
            min_battery: users.iter().filter_map(|p| p.conditions.min_battery).max(),
            wake_delay: users.iter().filter_map(|p| p.conditions.wake_delay).max(),
        };
        let m = &t.maintenance;
        for (kind, cron) in [(JobKind::Prune, &m.prune), (JobKind::Check, &m.check), (JobKind::Verify, &m.verify)] {
            let Some(expr) = cron.as_deref().filter(|c| !c.trim().is_empty()) else { continue };
            let Ok(schedule) = compile_cron(expr) else { continue };
            tasks.push(Task {
                key: kind.task_key(&t.name),
                kind,
                target: t.name.clone(),
                schedule,
                describe: format!("cron \"{expr}\""),
                conditions: conditions.clone(),
                enabled: true,
            });
        }
    }
    tasks
}

/// Loaded and validated configuration with resolved paths.
#[derive(Clone, Debug)]
pub struct Loaded {
    /// Effective configuration (local, possibly overlaid by the server).
    pub cfg: AgentConfig,
    /// Contents of the local `agent.toml`.
    pub base: AgentConfig,
    /// Targets/sources/plans come from the server.
    pub managed: bool,
    pub path: PathBuf,
    pub state_dir: PathBuf,
    pub secrets_dir: PathBuf,
    pub restic: PathBuf,
    pub rclone: PathBuf,
    pub rclone_config: Option<PathBuf>,
    pub schedules: HashMap<String, CompiledSchedule>,
    pub tasks: Vec<Task>,
    /// Default destination for restores.
    pub restore_dir: PathBuf,
    /// SMTP settings distributed by the server (mail fallback).
    pub smtp: Option<skytender_proto::api::SmtpConfig>,
    /// rclone.conf distributed by the server (contents); `rclone_config` then points to
    /// `<state_dir>/rclone.conf`.
    pub managed_rclone: Option<String>,
    pub fallback_mail_after: std::time::Duration,
}

impl Loaded {
    /// Loads `agent.toml` and, if present, the configuration pushed by the server.
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).with_context(|| format!("reading configuration {}", path.display()))?;
        let base: AgentConfig =
            toml::from_str(&text).with_context(|| format!("configuration {} is invalid", path.display()))?;
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let state_dir = state_dir_of(&base, abs.parent().unwrap_or(Path::new("/")));
        let managed = read_managed(&state_dir)?;
        Self::assemble(base, managed.as_ref(), path)
    }

    /// Combines the base and the optional managed configuration, then validates.
    pub fn assemble(base: AgentConfig, managed: Option<&ManagedConfig>, path: &Path) -> Result<Self> {
        let cfg = match managed {
            Some(m) => overlay(base.clone(), m),
            None => base.clone(),
        };
        let mut l = Self::from_config(cfg, path)?;
        l.base = base;
        l.managed = managed.is_some();
        if let Some(m) = managed {
            l.smtp = m.smtp.clone();
            l.fallback_mail_after = m.settings.fallback_mail_after;
            if let Some(rc) = &m.rclone_config {
                l.rclone_config = Some(managed_rclone_path(&l.state_dir));
                l.managed_rclone = Some(rc.clone());
            }
        }
        Ok(l)
    }

    pub fn from_config(cfg: AgentConfig, path: &Path) -> Result<Self> {
        let schedules = validate(&cfg)?;
        let tasks = build_tasks(&cfg, &schedules);
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
        let resolve = |p: &Path| if p.is_absolute() { p.to_path_buf() } else { dir.join(p) };

        let state_dir = state_dir_of(&cfg, &dir);
        let secrets_dir = cfg.agent.secrets_dir.as_deref().map(resolve).unwrap_or_else(|| dir.join("secrets"));
        let restic = find_binary("restic", cfg.agent.restic.as_deref().map(resolve))?;
        let rclone = find_binary("rclone", cfg.agent.rclone.as_deref().map(resolve))?;
        let rclone_config = match cfg.agent.rclone_config.as_deref() {
            Some(p) => Some(resolve(p)),
            None => Some(dir.join("rclone.conf")).filter(|p| p.exists()),
        };
        let restore_dir = cfg
            .agent
            .restore_dir
            .as_deref()
            .map(resolve)
            .unwrap_or_else(|| PathBuf::from("/var/tmp/skytender-restore"));
        Ok(Loaded {
            base: cfg.clone(),
            cfg,
            managed: false,
            path,
            state_dir,
            secrets_dir,
            restic,
            rclone,
            rclone_config,
            schedules,
            tasks,
            restore_dir,
            smtp: None,
            managed_rclone: None,
            fallback_mail_after: ManagedSettings::default().fallback_mail_after,
        })
    }

    /// Effective configuration in the shape the server maintains.
    pub fn managed_config(&self) -> ManagedConfig {
        ManagedConfig {
            epoch: self.cfg.epoch,
            rev: self.cfg.rev,
            settings: ManagedSettings {
                max_parallel_jobs: self.cfg.agent.max_parallel_jobs,
                retry_delay: self.cfg.agent.retry_delay,
                max_retries: self.cfg.agent.max_retries,
                fallback_mail_after: self.fallback_mail_after,
            },
            targets: self.cfg.targets.clone(),
            sources: self.cfg.sources.clone(),
            plans: self.cfg.plans.clone(),
            smtp: self.smtp.clone(),
            rclone_config: self.managed_rclone.clone(),
        }
    }

    /// Writes or removes the rclone.conf distributed by the server (see
    /// [`sync_managed_rclone`]).
    pub fn sync_rclone(&self) -> Result<bool> {
        sync_managed_rclone(&self.state_dir, self.managed_rclone.as_deref())
    }

    /// Address of the agent API; `None` = disabled.
    pub fn listen_addr(&self) -> Result<Option<std::net::SocketAddr>> {
        match self.cfg.agent.listen.as_deref() {
            Some("off") => Ok(None),
            Some(a) => Ok(Some(a.parse().with_context(|| format!("agent.listen '{a}' is not a valid address"))?)),
            None => Ok(Some(std::net::SocketAddr::from(([0, 0, 0, 0], skytender_pki::AGENT_PORT)))),
        }
    }

    pub fn password_file(&self, target: &Target) -> PathBuf {
        match &target.password_file {
            Some(p) if p.is_absolute() => p.clone(),
            Some(p) => self.path.parent().unwrap_or(Path::new("/")).join(p),
            None => self.secrets_dir.join(format!("{}.password", target.name)),
        }
    }

    pub fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy { delay: self.cfg.agent.retry_delay, max_retries: self.cfg.agent.max_retries }
    }

    pub fn db_path(&self) -> PathBuf {
        db_in(&self.state_dir)
    }

    pub fn socket_path(&self) -> PathBuf {
        socket_in(&self.state_dir)
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.state_dir.join("restic-cache")
    }

    /// Private directory for temporary files: exclude lists, rclone sockets.
    pub fn tmp_dir(&self) -> PathBuf {
        self.state_dir.join("tmp")
    }

    pub fn tools(&self) -> crate::restic::Tools {
        crate::restic::Tools {
            restic: self.restic.clone(),
            rclone: self.rclone.clone(),
            rclone_config: self.rclone_config.clone(),
            cache_dir: self.cache_dir(),
            rclone_transport: self.cfg.agent.rclone_transport,
            read_concurrency: self.cfg.agent.read_concurrency,
            socket_dir: Some(self.tmp_dir()),
        }
    }

    pub fn repo(&self, t: &Target) -> crate::restic::Repo {
        crate::restic::Repo {
            repository: t.repository(&self.cfg.node_id),
            password_file: self.password_file(t),
            connections: t.connections,
            pack_size_mib: t.pack_size_mib,
        }
    }

    pub fn task(&self, key: &str) -> Option<&Task> {
        self.tasks.iter().find(|t| t.key == key)
    }

    pub fn enabled_plans(&self) -> impl Iterator<Item = &Plan> {
        self.cfg.plans.iter().filter(|p| p.enabled)
    }
}

/// Checks cross-references and schedules; collects all errors at once.
pub fn validate(cfg: &AgentConfig) -> Result<HashMap<String, CompiledSchedule>> {
    let mut errors = Vec::new();
    if cfg.node_id.trim().is_empty() {
        errors.push("node_id is empty".to_string());
    }
    if cfg.node_name.trim().is_empty() {
        errors.push("node_name is empty".to_string());
    }
    if cfg.agent.max_parallel_jobs == 0 {
        errors.push("agent.max_parallel_jobs must be ≥ 1".to_string());
    }
    if !READ_CONCURRENCY.contains(&cfg.agent.read_concurrency) {
        errors.push(format!(
            "agent.read_concurrency must be {} to {}",
            READ_CONCURRENCY.start(),
            READ_CONCURRENCY.end()
        ));
    }
    let dup = |kind: &str, names: Vec<&str>, errors: &mut Vec<String>| {
        let mut seen = HashSet::new();
        for n in names {
            if n.is_empty() || n.contains(['/', ' ', ':']) {
                errors.push(format!("{kind} name '{n}' is invalid (empty, spaces, '/' or ':')"));
            }
            if !seen.insert(n) {
                errors.push(format!("{kind} '{n}' is defined more than once"));
            }
        }
    };
    dup("target", cfg.targets.iter().map(|t| t.name.as_str()).collect(), &mut errors);
    dup("source", cfg.sources.iter().map(|s| s.name.as_str()).collect(), &mut errors);
    dup("plan", cfg.plans.iter().map(|p| p.name.as_str()).collect(), &mut errors);

    for t in &cfg.targets {
        if t.remote.is_empty() || t.remote.ends_with(':') {
            errors.push(format!("target '{}': specify the remote without a trailing ':'", t.name));
        }
        if t.connections == 0 {
            errors.push(format!("target '{}': connections must be ≥ 1", t.name));
        }
        if !PACK_SIZES_MIB.contains(&t.pack_size_mib) {
            errors.push(format!(
                "target '{}': pack_size_mib must be {} to {}",
                t.name,
                PACK_SIZES_MIB.start(),
                PACK_SIZES_MIB.end()
            ));
        }
        let m = &t.maintenance;
        for (what, cron) in [("prune", &m.prune), ("check", &m.check), ("verify", &m.verify)] {
            if let Some(expr) = cron.as_deref().filter(|c| !c.trim().is_empty())
                && let Err(e) = compile_cron(expr)
            {
                errors.push(format!("target '{}': maintenance {what}: {e}", t.name));
            }
        }
        if m.verify.is_some() && m.verify_subset.trim().is_empty() {
            errors.push(format!("target '{}': verify_subset is missing (e.g. \"5%\")", t.name));
        }
    }
    for s in &cfg.sources {
        if s.paths.is_empty() {
            errors.push(format!("source '{}': no paths", s.name));
        }
        for p in &s.paths {
            if !Path::new(p).is_absolute() {
                errors.push(format!("source '{}': path '{p}' is not absolute", s.name));
            }
        }
    }
    let mut schedules = HashMap::new();
    for p in &cfg.plans {
        if cfg.source(&p.source).is_none() {
            errors.push(format!("plan '{}': source '{}' does not exist", p.name, p.source));
        }
        if cfg.target(&p.target).is_none() {
            errors.push(format!("plan '{}': target '{}' does not exist", p.name, p.target));
        }
        if p.conditions.min_battery.is_some_and(|b| b > 100) {
            errors.push(format!("plan '{}': min_battery > 100", p.name));
        }
        match CompiledSchedule::compile(&p.schedule) {
            Ok(s) => {
                schedules.insert(p.name.clone(), s);
            }
            Err(e) => errors.push(format!("plan '{}': {e}", p.name)),
        }
    }
    if errors.is_empty() { Ok(schedules) } else { bail!("Invalid configuration:\n  - {}", errors.join("\n  - ")) }
}

/// Finds a program: explicit path, then PATH, then the usual directories
/// (launchd/systemd start with a very minimal PATH).
pub fn find_binary(name: &str, explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p);
        }
        bail!("{name}: {} not found", p.display());
    }
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let extra = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from);
    std::env::split_paths(&path_var)
        .chain(extra)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .with_context(|| format!("{name} not found (set PATH or agent.{name} in the configuration)"))
}

/// Creates a new configuration with a fresh Node ID.
pub fn init_config(path: &Path, node_name: Option<String>, force: bool) -> Result<AgentConfig> {
    if path.exists() && !force {
        bail!("{} already exists (use --force to overwrite)", path.display());
    }
    let node_id = uuid::Uuid::new_v4().to_string();
    let node_name = node_name.unwrap_or_else(default_node_name);
    let text = template(&node_id, &node_name);
    let cfg: AgentConfig = toml::from_str(&text).context("internal template is invalid")?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
    Ok(cfg)
}

pub fn default_node_name() -> String {
    hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .map(|h| h.trim_end_matches(".local").split('.').next().unwrap_or("node").to_string())
        .unwrap_or_else(|| "node".into())
}

fn template(node_id: &str, node_name: &str) -> String {
    format!(
        r#"# Skytender agent configuration
# Docs: PLAN.md, section 5. After changes: `skytender agent reload` (or SIGHUP).

node_id = "{node_id}"
node_name = "{node_name}"

[agent]
# state_dir = "/var/lib/skytender"          # SQLite, restic cache, control socket
# secrets_dir = "/etc/skytender/secrets"    # repo passwords (generated when needed)
# rclone_config = "/etc/skytender/rclone.conf"  # an rclone.conf distributed by the server takes precedence
# rclone_transport = "socket"               # "stdio": let restic start rclone itself (slower for e.g. filen)
# read_concurrency = 4                      # files restic reads at once in a backup (1-64); 1 or 2 may suit hard disks
max_parallel_jobs = 1
retry_delay = "30m"
max_retries = 3

# Targets: the repo lives at rclone:<remote>:<base_path>/<node_id>
# [[target]]
# name = "pcloud"
# remote = "pcloud"
# base_path = "restic"
# connections = 16
# pack_size_mib = 16        # 64 for repos from about 500 GB: a quarter of the files
#
# [[target]]
# name = "internxt"
# remote = "internxt"
#
# [[target]]
# name = "kdrive"
# remote = "kdrive"

# Sources
# [[source]]
# name = "home"
# paths = ["/Users/me"]
# excludes = ["**/node_modules", "**/.venv"]

# Plans: servers/VMs with cron, laptops opportunistically with every/window/conditions
# [[plan]]
# name = "home-pcloud"
# source = "home"
# target = "pcloud"
# schedule = {{ cron = "0 1 * * *" }}
#
# [[plan]]
# name = "home-kdrive"
# source = "home"
# target = "kdrive"
# schedule = {{ every = "7d", window = "20:00-07:00" }}
# conditions = {{ ac_only = true, wake_delay = "10m" }}
# bandwidth = [{{ window = "08:00-22:00", upload_kib = 12500 }}]
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_parses_and_validates() {
        let cfg: AgentConfig = toml::from_str(&template("abc", "laptop")).unwrap();
        assert_eq!(cfg.node_name, "laptop");
        validate(&cfg).unwrap();
    }

    #[test]
    fn pack_size_is_checked() {
        let base: AgentConfig = toml::from_str(&template("id", "n")).unwrap();
        for (size, ok) in [(3, false), (4, true), (64, true), (128, true), (129, false)] {
            let t = format!(r#"{{"name":"p","remote":"p","pack_size_mib":{size}}}"#);
            let cfg = AgentConfig { targets: vec![serde_json::from_str(&t).unwrap()], ..base.clone() };
            let r = validate(&cfg);
            assert_eq!(r.is_ok(), ok, "{size}");
            if let Err(e) = r {
                assert!(e.to_string().contains("pack_size_mib must be 4 to 128"), "{e}");
            }
        }
    }

    #[test]
    fn read_concurrency_is_checked_and_stays_local() {
        let base: AgentConfig = toml::from_str(&template("id", "n")).unwrap();
        assert_eq!(base.agent.read_concurrency, 4);
        for (n, ok) in [(0, false), (1, true), (64, true), (65, false)] {
            let mut cfg = base.clone();
            cfg.agent.read_concurrency = n;
            let r = validate(&cfg);
            assert_eq!(r.is_ok(), ok, "{n}");
            if let Err(e) = r {
                assert!(e.to_string().contains("agent.read_concurrency must be 1 to 64"), "{e}");
            }
        }
        // a config from the server doesn't touch the node's own value
        let mut own = base.clone();
        own.agent.read_concurrency = 8;
        assert_eq!(overlay(own, &ManagedConfig::default()).agent.read_concurrency, 8);
    }

    #[test]
    fn validation_collects_errors() {
        let cfg: AgentConfig = toml::from_str(
            r#"
node_id = "x"
node_name = "y"
[[target]]
name = "a"
remote = "pcloud:"
[[source]]
name = "s"
paths = ["relative/path"]
[[plan]]
name = "p"
source = "nope"
target = "a"
schedule = { cron = "0 1 * * *", every = "1h" }
[[plan]]
name = "p"
source = "s"
target = "a"
schedule = { every = "1h" }
"#,
        )
        .unwrap();
        let err = validate(&cfg).unwrap_err().to_string();
        for needle in ["trailing", "not absolute", "'nope' does not exist", "only one", "more than once"] {
            assert!(err.contains(needle), "missing '{needle}' in:\n{err}");
        }
    }

    #[test]
    fn maintenance_tasks_per_used_target() {
        let cfg: AgentConfig = toml::from_str(
            r#"
node_id = "x"
node_name = "y"
[[target]]
name = "a"
remote = "r"
[[target]]
name = "unused"
remote = "r"
[[target]]
name = "b"
remote = "r"
maintenance = { prune = "0 3 * * *", check = "", verify_subset = "1%" }
[[source]]
name = "s"
paths = ["/x"]
[[plan]]
name = "p1"
source = "s"
target = "a"
schedule = { every = "24h" }
conditions = { ac_only = true, wake_delay = "5m" }
[[plan]]
name = "p2"
source = "s"
target = "a"
schedule = { cron = "0 1 * * *" }
conditions = { min_battery = 40, wake_delay = "10m" }
[[plan]]
name = "p3"
source = "s"
target = "b"
schedule = { cron = "0 2 * * *" }
"#,
        )
        .unwrap();
        let schedules = validate(&cfg).unwrap();
        let tasks = build_tasks(&cfg, &schedules);
        let keys: Vec<&str> = tasks.iter().map(|t| t.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["p1", "p2", "p3", "prune:a", "check:a", "verify:a", "prune:b", "verify:b"],
            "unspecified fields keep their default"
        );
        let prune_a = tasks.iter().find(|t| t.key == "prune:a").unwrap();
        assert!(prune_a.conditions.ac_only);
        assert_eq!(prune_a.conditions.min_battery, Some(40));
        assert_eq!(prune_a.conditions.wake_delay, Some(std::time::Duration::from_secs(600)));
        // a broken maintenance cron and a colon in the plan name are rejected
        let bad = toml::to_string(&cfg)
            .unwrap()
            .replace("0 3 * * *", "99 * * * *")
            .replace("name = \"p3\"", "name = \"p:3\"");
        let err = validate(&toml::from_str(&bad).unwrap()).unwrap_err().to_string();
        assert!(err.contains("maintenance prune") && err.contains("p:3"), "{err}");
    }

    #[test]
    fn relative_paths_resolve_next_to_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        let mut cfg: AgentConfig = toml::from_str(&template("abc", "laptop")).unwrap();
        cfg.agent.state_dir = Some("st".into());
        cfg.agent.restic = Some(std::env::current_exe().unwrap());
        cfg.agent.rclone = Some(std::env::current_exe().unwrap());
        let l = Loaded::from_config(cfg, &path).unwrap();
        assert_eq!(l.state_dir, dir.path().join("st"));
        assert_eq!(l.secrets_dir, dir.path().join("secrets"));
        assert_eq!(l.rclone_config, None);
    }

    #[test]
    fn managed_rclone_conf_overrides_local_and_keeps_refreshed_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        std::fs::write(dir.path().join("rclone.conf"), "[local]\ntype = local\n").unwrap();
        let mut base: AgentConfig = toml::from_str(&template("abc", "laptop")).unwrap();
        base.agent.state_dir = Some("st".into());
        base.agent.restic = Some(std::env::current_exe().unwrap());
        base.agent.rclone = Some(std::env::current_exe().unwrap());
        let st = dir.path().join("st");
        std::fs::create_dir(&st).unwrap();

        // without a central config: the local file next to agent.toml
        let m = ManagedConfig { epoch: 1, rev: 1, ..Default::default() };
        let l = Loaded::assemble(base.clone(), Some(&m), &path).unwrap();
        assert_eq!(l.rclone_config, Some(dir.path().join("rclone.conf")));
        assert!(!l.sync_rclone().unwrap());

        // central config: lives in the state directory and wins
        let v1 = "[pcloud]\ntype = pcloud\ntoken = old\n";
        let m = ManagedConfig { rclone_config: Some(v1.into()), ..m };
        let l = Loaded::assemble(base.clone(), Some(&m), &path).unwrap();
        assert_eq!(l.rclone_config, Some(st.join("rclone.conf")));
        assert_eq!(l.managed_config(), m);
        assert!(l.sync_rclone().unwrap());
        assert_eq!(std::fs::read_to_string(st.join("rclone.conf")).unwrap(), v1);
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(st.join("rclone.conf")).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // rclone refreshes the token locally → the same server version doesn't overwrite it
        let refreshed = "[pcloud]\ntype = pcloud\ntoken = new\n";
        std::fs::write(st.join("rclone.conf"), refreshed).unwrap();
        assert!(!l.sync_rclone().unwrap());
        assert_eq!(std::fs::read_to_string(st.join("rclone.conf")).unwrap(), refreshed);

        // a new server version replaces the file; a missing file is recreated
        let v2 = "[pcloud]\ntype = pcloud\ntoken = server\n";
        let l2 =
            Loaded::assemble(base.clone(), Some(&ManagedConfig { rclone_config: Some(v2.into()), ..m.clone() }), &path)
                .unwrap();
        assert!(l2.sync_rclone().unwrap());
        assert_eq!(std::fs::read_to_string(st.join("rclone.conf")).unwrap(), v2);
        std::fs::remove_file(st.join("rclone.conf")).unwrap();
        assert!(l2.sync_rclone().unwrap());
        assert!(st.join("rclone.conf").exists());

        // the server removes the central config → file gone, the local one applies again
        let l3 = Loaded::assemble(base, Some(&ManagedConfig { rclone_config: None, ..m }), &path).unwrap();
        assert!(l3.sync_rclone().unwrap());
        assert!(!st.join("rclone.conf").exists() && !st.join("rclone.conf.sha256").exists());
        assert_eq!(l3.rclone_config, Some(dir.path().join("rclone.conf")));
    }

    #[test]
    fn central_tokens_land_in_sections_without_own_token() {
        let server = "# central\n[pcloud]\ntype = pcloud\ntoken = {\"access_token\":\"p\"}\n\n[kdrive]\ntype = kdrive\ndrive_id = 42\n\n[crypt]\ntype = crypt\nremote = kdrive:x\n";
        let tokens = BTreeMap::from([
            ("kdrive".to_string(), "{\"access_token\":\"k1\",\"expiry\":\"2026-11-30T20:00:00Z\"}".to_string()),
            // pcloud has its own token line in the server version → left untouched
            ("pcloud".to_string(), "{\"access_token\":\"wrong\"}".to_string()),
        ]);
        let out = render_managed_rclone(server, &tokens);
        assert_eq!(
            out,
            "# central\n[pcloud]\ntype = pcloud\ntoken = {\"access_token\":\"p\"}\n\n[kdrive]\ntype = kdrive\ndrive_id = 42\ntoken = {\"access_token\":\"k1\",\"expiry\":\"2026-11-30T20:00:00Z\"}\n\n[crypt]\ntype = crypt\nremote = kdrive:x\n"
        );
        assert_eq!(render_managed_rclone(server, &BTreeMap::new()), server);
    }

    #[test]
    fn pushed_tokens_rewrite_managed_rclone_conf() {
        let dir = tempfile::tempdir().unwrap();
        let st = dir.path();
        let server = "[kdrive]\ntype = kdrive\n";
        assert!(sync_managed_rclone(st, Some(server)).unwrap());
        assert_eq!(std::fs::read_to_string(st.join("rclone.conf")).unwrap(), server);

        let t1 = BTreeMap::from([("kdrive".to_string(), "{\"access_token\":\"a1\"}".to_string())]);
        store_rclone_tokens(st, Some(server), &t1).unwrap();
        assert_eq!(
            std::fs::read_to_string(st.join("rclone.conf")).unwrap(),
            "[kdrive]\ntype = kdrive\ntoken = {\"access_token\":\"a1\"}\n"
        );
        assert_eq!(read_rclone_tokens(st), t1);
        assert_eq!(rclone_tokens_digest(&t1)["kdrive"], rclone_sha256("{\"access_token\":\"a1\"}"));

        // New server version: tokens are inserted again
        let server2 = "[kdrive]\ntype = kdrive\ndrive_id = 7\n";
        assert!(sync_managed_rclone(st, Some(server2)).unwrap());
        assert!(
            std::fs::read_to_string(st.join("rclone.conf"))
                .unwrap()
                .ends_with("drive_id = 7\ntoken = {\"access_token\":\"a1\"}\n")
        );

        let conf = st.join("rclone.conf");
        assert_eq!(expired_central_token(Some(&conf), "kdrive"), None, "no expiry: no verdict");
        let old = BTreeMap::from([(
            "kdrive".to_string(),
            "{\"access_token\":\"a\",\"expiry\":\"2020-01-01T00:00:00Z\"}".to_string(),
        )]);
        store_rclone_tokens(st, Some(server2), &old).unwrap();
        assert!(expired_central_token(Some(&conf), "kdrive").unwrap().contains("server"));
        assert_eq!(expired_central_token(Some(&conf), "pcloud"), None);

        // Central config removed → tokens gone too
        assert!(sync_managed_rclone(st, None).unwrap());
        assert!(read_rclone_tokens(st).is_empty() && !st.join("rclone-tokens.json").exists());
    }
}
