//! `skytender`: one binary for agent, server and CLI.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, Utc};
use clap::{Parser, Subcommand};
use skytender_agent::config::{self, Loaded};
use skytender_agent::control::{self, Request};
use skytender_agent::{daemon, fmt_bytes};
use skytender_proto::status::{AgentStatus, JobKind, JobRecord, Progress};

mod migrate;
mod setup;

#[derive(Parser)]
#[command(name = "skytender", version, about = "Centrally managed restic backups")]
struct Cli {
    /// Agent config (default: /etc/skytender/agent.toml or
    /// /Library/Application Support/skytender/agent.toml)
    #[arg(long, short, global = true, env = "SKYTENDER_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Backup agent on this node
    #[command(subcommand)]
    Agent(AgentCmd),
    /// Management server (web UI, discovery, config push, alerts)
    #[command(subcommand)]
    Server(ServerCmd),
    /// Open an emergency kit (no server needed)
    #[command(subcommand)]
    Kit(KitCmd),
    /// Move an installation of the former `cbackup` to the new paths (run by the package scripts)
    #[command(hide = true)]
    MigrateLegacy,
}

#[derive(Subcommand)]
enum KitCmd {
    /// Decrypt an emergency kit and print it in readable form (passphrase: SKYTENDER_PASSPHRASE or stdin)
    Open {
        file: PathBuf,
        /// Also write each node's rclone.conf into this directory (mode 0600)
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ServerCmd {
    /// Make this machine a server in one step (as root): system user, data directory, a new
    /// fleet or an imported bundle, and the service started at every boot
    Setup {
        /// Fleet name for a new fleet (shown in the CA certificate)
        #[arg(long, default_value = "home", conflicts_with = "import")]
        name: String,
        /// Import this fleet bundle instead of creating a new fleet (move or standby;
        /// passphrase: SKYTENDER_PASSPHRASE or stdin)
        #[arg(long, value_name = "BUNDLE")]
        import: Option<PathBuf>,
        /// With --import: set up as a standby of this server API, e.g. server:8444
        #[arg(long, requires = "import", value_name = "HOST:8444")]
        standby: Option<String>,
        /// With --import: only take over the CA and vault, leave the database empty
        #[arg(long, requires = "import")]
        ca_only: bool,
    },
    /// System user and data directory for the server, handed over to that user (run by the package scripts)
    #[command(hide = true)]
    Prepare,
    /// Create a new fleet (CA, certificates, database, admin password)
    Init {
        /// Data directory (default: /var/lib/skytender-server or /Library/Application Support/skytender-server)
        #[arg(long, env = "SKYTENDER_SERVER_DATA")]
        data: Option<PathBuf>,
        /// Fleet name (shown in the CA certificate)
        #[arg(long, default_value = "home")]
        name: String,
    },
    /// Run the server in the foreground
    Run {
        #[arg(long, env = "SKYTENDER_SERVER_DATA")]
        data: Option<PathBuf>,
        /// Web UI address
        #[arg(long, default_value = "0.0.0.0:8443")]
        listen: std::net::SocketAddr,
        /// Server API address (replication to the standby, mTLS)
        #[arg(long, default_value = "0.0.0.0:8444")]
        api_listen: std::net::SocketAddr,
    },
    /// Make a standby (or demoted server) the active server (stop the server first)
    Promote {
        #[arg(long, env = "SKYTENDER_SERVER_DATA")]
        data: Option<PathBuf>,
    },
    /// Export a fleet bundle (passphrase: SKYTENDER_PASSPHRASE or stdin)
    ExportBundle {
        #[arg(long, env = "SKYTENDER_SERVER_DATA")]
        data: Option<PathBuf>,
        #[arg(long)]
        out: PathBuf,
        /// Leave out the database (the new server picks up the config from the agents)
        #[arg(long)]
        no_db: bool,
    },
    /// Import a fleet bundle into a new data directory (migration or standby)
    ImportBundle {
        file: PathBuf,
        #[arg(long, env = "SKYTENDER_SERVER_DATA")]
        data: Option<PathBuf>,
        /// Set up as a standby; server API of the active server, e.g. laptop:8444
        #[arg(long)]
        standby: Option<String>,
        /// Only take over the CA and vault, leave the database empty
        #[arg(long)]
        ca_only: bool,
    },
    /// Create an emergency kit (passphrase: SKYTENDER_PASSPHRASE or stdin)
    EmergencyKit {
        #[arg(long, env = "SKYTENDER_SERVER_DATA")]
        data: Option<PathBuf>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Set the admin password (reads one line from stdin)
    SetPassword {
        #[arg(long, env = "SKYTENDER_SERVER_DATA")]
        data: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum AgentCmd {
    /// Create a new config with a fresh node ID
    Init {
        /// Display name (default: hostname)
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// Run the agent in the foreground (for launchd/systemd)
    Run,
    /// Check the config and tools
    Check,
    /// Status of the running agent
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Run plans now (ignores laptop conditions)
    RunNow {
        plans: Vec<String>,
        /// All enabled plans
        #[arg(long)]
        all: bool,
        /// Wait and show progress
        #[arg(long, short)]
        wait: bool,
    },
    /// Cancel a running job; a cancelled backup removes the data it uploaded from the target
    Cancel {
        /// Plan name or task key (`prune:<target>`); a queued plan is dropped from the queue
        #[arg(required_unless_present = "job", conflicts_with = "job")]
        plan: Option<String>,
        /// Job ID instead of a plan (see `skytender agent status`)
        #[arg(long)]
        job: Option<i64>,
    },
    /// Reload the config
    Reload,
    /// Job history
    Jobs {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        plan: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List a target's snapshots
    Snapshots { target: String },
    /// Contents of a snapshot directory (one level)
    Ls {
        target: String,
        snapshot: String,
        #[arg(default_value = "/")]
        path: String,
    },
    /// Restore files/directories from a snapshot (via the running agent)
    Restore {
        target: String,
        snapshot: String,
        /// Absolute paths in the snapshot (`/` = everything)
        #[arg(required = true)]
        paths: Vec<String>,
        /// Destination directory (default: new folder under agent.restore_dir)
        #[arg(long)]
        to: Option<String>,
        /// never | if-newer | if-changed | always
        #[arg(long, default_value = "never")]
        overwrite: String,
    },
    /// Show the pairing code (for the server UI)
    PairingCode,
    /// Unpair (the agent must be stopped)
    Unpair,
    /// Buffered events (JSON lines)
    Events {
        #[arg(long, default_value_t = 0)]
        since: i64,
        #[arg(short = 'n', long, default_value_t = 100)]
        limit: usize,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let filter = tracing_subscriber::EnvFilter::try_from_env("SKYTENDER_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    use std::io::IsTerminal;
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();

    if let Err(e) = run(cli).await {
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    let path = cli.config.unwrap_or_else(config::default_config_path);
    match cli.cmd {
        Cmd::Agent(cmd) => agent(cmd, path).await,
        Cmd::Server(cmd) => server(cmd).await,
        Cmd::MigrateLegacy => {
            for line in migrate::run(&migrate::default_pairs())? {
                println!("skytender: {line}");
            }
            Ok(())
        }
        Cmd::Kit(KitCmd::Open { file, out }) => {
            let pw = passphrase(false)?;
            let kit = skytender_server::kit::open(&std::fs::read(&file)?, &pw)?;
            print!("{}", skytender_server::kit::render(&kit));
            if let Some(dir) = out {
                skytender_agent::restic::create_private_dir(&dir)?;
                if let Some(c) = &kit.rclone_config {
                    let p = dir.join("central-rclone.conf");
                    skytender_agent::config::write_private_file(&p, c.as_bytes())?;
                    eprintln!("written: {}", p.display());
                }
                for n in &kit.nodes {
                    if let Some(c) = &n.secrets.rclone_config {
                        let p = dir.join(format!("{}-rclone.conf", n.secrets.node_name));
                        skytender_agent::config::write_private_file(&p, c.as_bytes())?;
                        eprintln!("written: {}", p.display());
                    }
                }
            }
            Ok(())
        }
    }
}

/// Passphrase from SKYTENDER_PASSPHRASE, typed (hidden) or one line from stdin.
fn passphrase(confirm: bool) -> Result<String> {
    if let Ok(p) = std::env::var("SKYTENDER_PASSPHRASE") {
        return Ok(p);
    }
    read_secret("Passphrase (at least 12 characters)", confirm)
}

/// One secret line. Typed at a terminal it isn't shown (and asked twice if `confirm`);
/// otherwise it is read from stdin, so scripts can pipe it in.
fn read_secret(what: &str, confirm: bool) -> Result<String> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }
    eprint!("{what}, not shown while typing: ");
    let a = rpassword::read_password().context("reading from the terminal")?;
    if confirm {
        eprint!("Repeat: ");
        if a != rpassword::read_password().context("reading from the terminal")? {
            bail!("the entries don't match");
        }
    }
    Ok(a)
}

async fn server(cmd: ServerCmd) -> Result<()> {
    let dir = |d: Option<PathBuf>| d.unwrap_or_else(skytender_server::default_data_dir);
    match cmd {
        ServerCmd::Setup { name, import, standby, ca_only } => {
            setup::require_root()?;
            let acct = setup::prepare()?;
            let data = setup::data_dir();
            if setup::is_set_up(&data) {
                if import.is_some() {
                    bail!("{} already contains a fleet; import only into a new server", data.display());
                }
                println!("Already set up in {}; (re)starting the service.", data.display());
            } else if let Some(file) = import {
                import_bundle(&file, &data, standby, ca_only)?;
            } else {
                init_fleet(&data, &name)?;
            }
            setup::hand_over(&data, acct)?;
            setup::start_service()?;
            println!();
            println!("Server started as user {}; it starts again at every boot.", setup::user_name());
            println!("  Web UI   https://{}:8443", skytender_agent::config::default_node_name());
            println!("  Log      {}", setup::log_hint());
            Ok(())
        }
        ServerCmd::Prepare => {
            setup::require_root()?;
            setup::prepare()?;
            Ok(())
        }
        ServerCmd::Init { data, name } => init_fleet(&dir(data), &name),
        ServerCmd::Run { data, listen, api_listen } => skytender_server::run(dir(data), listen, api_listen).await,
        ServerCmd::Promote { data } => {
            let st = skytender_server::open_state(&dir(data))?;
            let epoch = skytender_server::replica::promote(&st).await?;
            println!(
                "This server is now active (epoch {epoch}). Start the server; the agents follow on the next poll."
            );
            Ok(())
        }
        ServerCmd::ExportBundle { data, out, no_db } => {
            let st = skytender_server::open_state(&dir(data))?;
            let pw = passphrase(true)?;
            let b = skytender_server::bundle::export(&st.data, &st.db, &st.fleet(), &pw, !no_db)?;
            skytender_agent::config::write_private_file(&out, &b)?;
            println!("Fleet bundle written: {} ({} KiB, epoch {})", out.display(), b.len() / 1024, st.db.epoch()?);
            Ok(())
        }
        ServerCmd::ImportBundle { file, data, standby, ca_only } => import_bundle(&file, &dir(data), standby, ca_only),
        ServerCmd::EmergencyKit { data, out } => {
            let st = skytender_server::open_state(&dir(data))?;
            let pw = passphrase(true)?;
            let kit = skytender_server::kit::build(&st)?;
            let b = skytender_server::kit::export(&st, &pw)?;
            skytender_agent::config::write_private_file(&out, &b)?;
            println!("Emergency kit written: {} ({} nodes)", out.display(), kit.nodes.len());
            if !kit.missing.is_empty() {
                println!("WARNING: no secrets for {}", kit.missing.join(", "));
            }
            Ok(())
        }
        ServerCmd::SetPassword { data } => {
            let pw = read_secret("New admin password (at least 10 characters)", true)?;
            skytender_server::set_password(&dir(data), &pw)?;
            println!("Password set.");
            Ok(())
        }
    }
}

fn init_fleet(data: &std::path::Path, name: &str) -> Result<()> {
    let pw = skytender_server::init(data, name)?;
    let fleet = skytender_server::fleet::Fleet::load(data)?;
    println!("Fleet created in {}", data.display());
    println!("  Fleet CA   {}", fleet.fingerprint());
    println!("  Server ID  {}", fleet.server_id);
    println!("  Admin password: {pw}");
    println!("Write down the password (change it with `skytender server set-password`).");
    println!("Important: back up {}. The CA key can't be recovered.", data.join("fleet").display());
    Ok(())
}

fn import_bundle(file: &std::path::Path, data: &std::path::Path, standby: Option<String>, ca_only: bool) -> Result<()> {
    let bytes = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let pw = passphrase(false)?;
    let opts = skytender_server::bundle::ImportOptions { standby, ca_only };
    let r = skytender_server::bundle::import(&bytes, &pw, data, &opts)?;
    println!(
        "Bundle from {} ({}) imported into {}",
        r.from_server,
        r.created.with_timezone(&Local).format("%Y-%m-%d %H:%M"),
        data.display()
    );
    println!("  Fleet CA   {}", r.fleet);
    println!("  Server ID  {} (new)", r.server_id);
    println!("  Role       {}", r.mode.label());
    println!("  Epoch      {}", r.epoch);
    if let Some(pw) = r.admin_password {
        println!("  Admin password: {pw}");
    }
    if r.mode == skytender_server::role::Mode::Active {
        println!("Once started, this server takes over the agents; an old server that's still running gets rejected.");
    }
    Ok(())
}

async fn agent(cmd: AgentCmd, path: PathBuf) -> Result<()> {
    match cmd {
        AgentCmd::Init { name, force } => {
            let cfg = config::init_config(&path, name, force)?;
            println!("Config created: {}", path.display());
            println!("  node_id   = {}", cfg.node_id);
            println!("  node_name = {}", cfg.node_name);
            println!("Add targets, sources and plans, then run `skytender agent check`.");
            Ok(())
        }
        AgentCmd::Run => daemon::run(path).await,
        AgentCmd::Check => check(&path).await,
        AgentCmd::Status { json } => {
            let state = config::state_dir_lenient(&path)?;
            let r = control::request(&config::socket_in(&state), &Request::Status).await?;
            let st = r.status.context(r.message.unwrap_or_default())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                print_status(&st);
            }
            Ok(())
        }
        AgentCmd::RunNow { plans, all, wait } => {
            let state = config::state_dir_lenient(&path)?;
            let plans: Vec<String> =
                if all { Loaded::load(&path)?.enabled_plans().map(|p| p.name.clone()).collect() } else { plans };
            if plans.is_empty() {
                bail!("specify a plan or --all");
            }
            let r = control::request(&config::socket_in(&state), &Request::RunNow { plans: plans.clone() }).await?;
            println!("{}", r.message.unwrap_or_default());
            if !r.ok {
                bail!("not all plans were started");
            }
            if wait {
                wait_for(&state, &plans).await?;
            }
            Ok(())
        }
        AgentCmd::Cancel { plan, job } => {
            let state = config::state_dir_lenient(&path)?;
            let r = control::request(&config::socket_in(&state), &Request::Cancel { job_id: job, plan }).await?;
            println!("{}", r.message.unwrap_or_default());
            if !r.ok {
                bail!("nothing cancelled");
            }
            Ok(())
        }
        AgentCmd::Reload => {
            let state = config::state_dir_lenient(&path)?;
            let r = control::request(&config::socket_in(&state), &Request::Reload).await?;
            println!("{}", r.message.unwrap_or_default());
            if !r.ok {
                bail!("reload failed");
            }
            Ok(())
        }
        AgentCmd::Jobs { limit, plan, json } => {
            let state = config::state_dir_lenient(&path)?;
            let jobs = daemon::open_store(&state)?.recent_jobs(limit, plan.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&jobs)?);
            } else {
                print_jobs(&jobs);
            }
            Ok(())
        }
        AgentCmd::Snapshots { target } => {
            let cfg = Loaded::load(&path)?;
            let t = cfg.cfg.target(&target).with_context(|| format!("unknown target '{target}'"))?;
            let snaps = cfg.tools().snapshots(&cfg.repo(t)).await?;
            println!("{:<10} {:<17} {:<20} {:>10} PATHS", "ID", "TIME", "PLAN", "SIZE");
            for s in snaps {
                println!(
                    "{:<10} {:<17} {:<20} {:>10} {}",
                    s.short_id,
                    s.time.with_timezone(&Local).format("%Y-%m-%d %H:%M"),
                    s.plan().unwrap_or("-"),
                    s.summary.as_ref().map(|x| fmt_bytes(x.total_bytes_processed)).unwrap_or_else(|| "-".into()),
                    s.paths.join(", ")
                );
            }
            Ok(())
        }
        AgentCmd::Ls { target, snapshot, path: dir } => {
            let cfg = Loaded::load(&path)?;
            let t = cfg.cfg.target(&target).with_context(|| format!("unknown target '{target}'"))?;
            for e in cfg.tools().ls(&cfg.repo(t), &snapshot, &dir).await? {
                let size = e.size.map(fmt_bytes).unwrap_or_default();
                println!("{:<4} {:>10}  {}{}", e.kind, size, e.path, if e.kind == "dir" { "/" } else { "" });
            }
            Ok(())
        }
        AgentCmd::Restore { target, snapshot, paths, to, overwrite } => {
            let state = config::state_dir_lenient(&path)?;
            let req =
                skytender_proto::api::RestoreRequest { target, snapshot, include: paths, destination: to, overwrite };
            let r = control::request(&config::socket_in(&state), &Request::Restore { request: Box::new(req) }).await?;
            println!("{}", r.message.unwrap_or_default());
            if !r.ok {
                bail!("restore not started");
            }
            println!("Progress: `skytender agent status`, result: `skytender agent jobs`");
            Ok(())
        }
        AgentCmd::PairingCode => {
            let state = config::state_dir_lenient(&path)?;
            match skytender_agent::identity::read_code(&state)? {
                Some(code) => println!("{code}"),
                None => println!("Agent is already paired."),
            }
            Ok(())
        }
        AgentCmd::Unpair => {
            let state = config::state_dir_lenient(&path)?;
            if control::request(&config::socket_in(&state), &Request::Status).await.is_ok() {
                bail!("agent is still running; stop it first (systemctl stop skytender-agent or launchctl bootout)");
            }
            skytender_agent::identity::unpair(&state)?;
            let _ = std::fs::remove_file(skytender_agent::config::managed_path(&state));
            let _ = std::fs::remove_file(state.join("epoch"));
            println!("Unpaired. Once started, the agent shows a new pairing code.");
            println!("The server-managed config was removed; the local agent.toml applies again.");
            Ok(())
        }
        AgentCmd::Events { since, limit } => {
            let state = config::state_dir_lenient(&path)?;
            for e in daemon::open_store(&state)?.events_since(since, limit)? {
                println!("{}", serde_json::to_string(&e)?);
            }
            Ok(())
        }
    }
}

async fn check(path: &std::path::Path) -> Result<()> {
    let cfg = Loaded::load(path)?;
    println!("Config OK: {}", cfg.path.display());
    println!("  Node        {} ({})", cfg.cfg.node_name, cfg.cfg.node_id);
    println!("  State       {}", cfg.state_dir.display());
    println!("  Secrets     {}", cfg.secrets_dir.display());
    let (rv, cv) = daemon::tool_versions(&cfg).await;
    println!("  restic      {} → {}", cfg.restic.display(), rv.as_deref().unwrap_or("NOT EXECUTABLE"));
    println!("  rclone      {} → {}", cfg.rclone.display(), cv.as_deref().unwrap_or("NOT EXECUTABLE"));
    println!(
        "  rclone.conf {}",
        cfg.rclone_config
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(the user's rclone default)".into())
    );
    println!("\nTargets:");
    for t in &cfg.cfg.targets {
        let pw = cfg.password_file(t);
        let pw_state = if pw.exists() { "exists" } else { "created on first run" };
        println!(
            "  {:<12} {}  ({} connections, {} MiB packs)",
            t.name,
            t.repository(&cfg.cfg.node_id),
            t.connections,
            t.pack_size_mib
        );
        println!("  {:<12} Password: {} ({pw_state})", "", pw.display());
    }
    println!("\nPlans:");
    let store = daemon::open_store(&cfg.state_dir).ok();
    let now = Utc::now();
    for p in &cfg.cfg.plans {
        let st = store.as_ref().and_then(|s| s.plan_state(&p.name).ok()).unwrap_or_default();
        let next = cfg.schedules.get(&p.name).and_then(|s| s.next_due(&st, now, cfg.retry_policy()));
        let cond = if p.conditions.is_empty() { String::new() } else { format!("  [{}]", p.conditions.describe()) };
        println!(
            "  {:<20} {} → {}  {}  next: {}{}{cond}",
            p.name,
            p.source,
            p.target,
            p.schedule.describe(),
            fmt_time(next),
            if p.enabled { "" } else { "  (disabled)" },
        );
    }
    if rv.is_none() || cv.is_none() {
        bail!("restic or rclone is not executable");
    }
    if let Some(v) = rv.as_deref().and_then(skytender_proto::api::restic_version)
        && v < skytender_proto::api::MIN_RESTIC
    {
        bail!(
            "restic {}.{} is too old; at least {}.{} is required (official binary: github.com/restic/restic/releases)",
            v.0,
            v.1,
            skytender_proto::api::MIN_RESTIC.0,
            skytender_proto::api::MIN_RESTIC.1
        );
    }
    Ok(())
}

async fn wait_for(state: &std::path::Path, plans: &[String]) -> Result<()> {
    let mut last_job = std::collections::HashMap::new();
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let st = control::request(&config::socket_in(state), &Request::Status).await?.status.context("no status")?;
        let mut active = false;
        for p in plans {
            if let Some(r) = st.running.iter().find(|r| &r.plan == p) {
                active = true;
                last_job.insert(p.clone(), r.job_id);
                match &r.progress {
                    pr if r.cancelling => eprintln!("  {p}: {}", fmt_cancelling(r.kind, pr.as_ref())),
                    Some(pr) => eprintln!("  {p}: {}", fmt_progress(pr)),
                    None => eprintln!("  {p}: starting …"),
                }
            } else if st.plans.iter().any(|s| &s.name == p && s.queued) {
                active = true;
                eprintln!("  {p}: queued");
            }
        }
        if !active {
            break;
        }
    }
    let store = daemon::open_store(state)?;
    let mut jobs = Vec::new();
    let mut failed = false;
    for id in last_job.values() {
        if let Some(j) = store.job(*id)? {
            failed |= !j.status.is_ok();
            jobs.push(j);
        }
    }
    jobs.sort_by_key(|j| j.id);
    print_jobs(&jobs);
    if failed {
        bail!("at least one run did not succeed");
    }
    Ok(())
}

fn fmt_time(t: Option<DateTime<Utc>>) -> String {
    match t {
        None => "-".into(),
        Some(t) => {
            let l = t.with_timezone(&Local);
            if l.date_naive() == Local::now().date_naive() {
                l.format("%H:%M:%S").to_string()
            } else {
                l.format("%Y-%m-%d %H:%M").to_string()
            }
        }
    }
}

fn fmt_secs(s: u64) -> String {
    match s {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 => format!("{} min", s / 60),
        s => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

fn fmt_progress(p: &Progress) -> String {
    let percent = p.percent_done * 100.0;
    match &p.step {
        Some(step) if p.total_files > 0 => format!("{step}  {percent:.1}%  {} / {}", p.files_done, p.total_files),
        Some(step) => format!("{step} …"),
        None => format!(
            "{percent:5.1}%  {} / {}  {} files{}  ETA {}",
            fmt_bytes(p.bytes_done),
            fmt_bytes(p.total_bytes),
            p.files_done,
            p.transfer.map(|t| format!("  {}", skytender_agent::fmt_transfer(&t))).unwrap_or_default(),
            p.seconds_remaining.map(fmt_secs).unwrap_or_else(|| "?".into())
        ),
    }
}

/// A cancelled backup removes the data it uploaded, step by step; other jobs just stop.
fn fmt_cancelling(kind: JobKind, progress: Option<&Progress>) -> String {
    match progress {
        Some(p) if kind == JobKind::Backup && p.step.is_some() => format!("cancelling: {}", fmt_progress(p)),
        _ => "cancelling …".into(),
    }
}

fn print_status(st: &AgentStatus) {
    println!("Node {} ({}) · Agent {} · rev {} · epoch {}", st.node_name, st.node_id, st.version, st.rev, st.epoch);
    println!(
        "{} · {}",
        st.restic_version.as_deref().unwrap_or("restic ?"),
        st.rclone_version.as_deref().unwrap_or("rclone ?")
    );
    let power = match st.power {
        Some(p) => format!(
            "{}{}",
            if p.on_ac { "AC power" } else { "battery" },
            p.battery_percent.map(|b| format!(", {b}%")).unwrap_or_default()
        ),
        None => "unknown".into(),
    };
    println!(
        "Power: {power} · running since {} · awake since {}",
        fmt_time(Some(st.started_at)),
        fmt_time(Some(st.awake_since))
    );
    if !st.running.is_empty() {
        println!("\nRunning:");
        for r in &st.running {
            let prog = r.progress.as_ref().map(fmt_progress).unwrap_or_else(|| "starting …".into());
            let init = if r.initial { " [initial backup]" } else { "" };
            let prog = if r.cancelling { fmt_cancelling(r.kind, r.progress.as_ref()) } else { prog };
            println!("  #{} {} → {} ({}){init}  {prog}", r.job_id, r.plan, r.target, r.trigger);
        }
    }
    if !st.waiting_restores.is_empty() {
        println!("\nWaiting for maintenance to finish:");
        for r in &st.waiting_restores {
            println!("  restore from {} to {}", r.target, r.destination);
        }
    }
    println!(
        "\n{:<20} {:<10} {:<28} {:<16} {:<12} {:<16} NOTE",
        "PLAN", "TARGET", "SCHEDULE", "LAST SUCCESS", "STATUS", "NEXT"
    );
    for p in &st.plans {
        let status = p.last_status.map(|s| s.to_string()).unwrap_or_else(|| "-".into());
        let mut note = Vec::new();
        if !p.enabled {
            note.push("disabled".to_string());
        }
        if p.queued {
            note.push("queued".into());
        }
        if p.consecutive_failures > 0 {
            note.push(format!("{} failures in a row", p.consecutive_failures));
        }
        if let Some(b) = &p.blocked_by {
            note.push(b.clone());
        }
        println!(
            "{:<20} {:<10} {:<28} {:<16} {:<12} {:<16} {}",
            p.name,
            p.target,
            p.schedule,
            fmt_time(p.last_success),
            status,
            fmt_time(p.next_due),
            note.join(", ")
        );
    }
}

fn print_jobs(jobs: &[JobRecord]) {
    println!(
        "{:>5} {:<20} {:<10} {:<16} {:>8} {:<11} {:>7} {:>10} {:>8} {:>4} {:<9} ERROR",
        "ID", "PLAN", "TRIGGER", "START", "DURATION", "STATUS", "NEW", "UPLOAD", "MBIT/S", "RTRY", "SNAPSHOT"
    );
    for j in jobs {
        let trig = format!("{}{}", j.trigger, if j.initial { "*" } else { "" });
        println!(
            "{:>5} {:<20} {:<10} {:<16} {:>8} {:<11} {:>7} {:>10} {:>8} {:>4} {:<9} {}",
            j.id,
            j.plan,
            trig,
            fmt_time(Some(j.started_at)),
            j.duration_secs.map(|s| fmt_secs(s as u64)).unwrap_or_else(|| "-".into()),
            j.status,
            j.files_new.map(|n| n.to_string()).unwrap_or_else(|| "-".into()),
            j.data_added_packed.or(j.data_added).map(fmt_bytes).unwrap_or_else(|| "-".into()),
            j.upload_mbit_s().map(|m| format!("{m:.0}")).unwrap_or_else(|| "-".into()),
            j.retries,
            j.snapshot_id.as_deref().map(|s| &s[..s.len().min(8)]).unwrap_or("-"),
            j.error.as_deref().and_then(|e| e.lines().next()).or(j.detail.as_deref()).unwrap_or("")
        );
    }
}
