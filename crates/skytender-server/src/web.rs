//! Web UI: server-rendered (askama), live sections via htmx.

use std::collections::{BTreeMap, HashMap};

use askama::Template;
use axum::Router;
use axum::extract::{Form, Path, Query, Request, State as AxState};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use chrono::{DateTime, Local, Utc};
use rust_embed::RustEmbed;
use serde::Deserialize;
use skytender_agent::config::validate;
use skytender_proto::api::{OVERWRITE_MODES, Reclaimable, RestoreRequest, SnapshotInfo};
use skytender_proto::config::{
    AgentConfig, BandwidthRule, Conditions, DEFAULT_PACK_SIZE_MIB, Maintenance, PACK_SIZES_MIB, Plan, Retention,
    Schedule, Source, Target, default_pack_size,
};
use skytender_proto::event::{Event, EventKind};
use skytender_proto::status::{JobKind, JobRecord, JobStatus};

use crate::db::{NodeRow, NodeState};
use crate::mail::Smtp;
use crate::{State, agents, auth};

#[derive(RustEmbed)]
#[folder = "static/"]
struct Assets;

pub fn router(st: State) -> Router {
    let protected = Router::new()
        .route("/", get(dashboard))
        .route("/p/dashboard", get(dashboard_partial))
        .route("/nodes/{id}", get(node_page))
        .route("/p/nodes/{id}", get(node_partial))
        .route("/p/nodes/{id}/events", get(node_events_partial))
        .route("/p/nodes/{id}/state", get(node_state_partial))
        .route("/p/nodes/{id}/plans/{name}/restic-ls", get(plan_restic_ls))
        .route("/nodes/{id}/pair", post(node_pair))
        .route("/nodes/{id}/settings", post(node_settings))
        .route("/nodes/{id}/forget", post(node_forget))
        .route("/nodes/{id}/poll", post(node_poll))
        .route("/nodes/{id}/plans/{name}/run", post(plan_run))
        .route("/nodes/{id}/maintenance/{target}/{kind}/run", post(maintenance_run))
        .route("/nodes/{id}/jobs/{job}/cancel", post(job_cancel))
        .route("/nodes/{id}/targets/{target}/snapshots", get(snapshots_page))
        .route("/nodes/{id}/targets/{target}/leftover/delete", post(leftover_delete))
        .route("/p/nodes/{id}/targets/{target}/leftover/delete", get(leftover_delete_dialog))
        .route("/p/nodes/{id}/targets/{target}/leftover/delete/backups", get(leftover_delete_backups))
        .route("/p/nodes/{id}/targets/{target}/leftover/delete/space", get(leftover_delete_space))
        .route("/nodes/{id}/targets/{target}/snapshots/{snap}", get(browse_page))
        .route("/nodes/{id}/targets/{target}/snapshots/{snap}/restore", post(restore_submit))
        .route("/nodes/{id}/sources/new", get(source_new).post(source_create))
        .route("/nodes/{id}/sources/{name}", get(source_edit).post(source_update))
        .route("/nodes/{id}/sources/{name}/delete", post(source_delete))
        .route("/nodes/{id}/plans/new", get(plan_new).post(plan_create))
        .route("/nodes/{id}/plans/{name}", get(plan_edit).post(plan_update))
        .route("/nodes/{id}/plans/{name}/delete", post(plan_delete))
        .route("/p/nodes/{id}/plans/{name}/delete", get(plan_delete_dialog))
        .route("/p/nodes/{id}/plans/{name}/delete/backups", get(plan_delete_backups))
        .route("/p/nodes/{id}/plans/{name}/delete/space", get(plan_delete_space))
        .route("/targets", get(targets_page))
        .route("/targets/new", get(target_new).post(target_create))
        .route("/rclone", post(rclone_save))
        .route("/rclone/delete", post(rclone_delete))
        .route("/rclone/token", post(rclone_token))
        .route("/targets/{name}", get(target_edit).post(target_update))
        .route("/targets/{name}/delete", post(target_delete))
        .route("/settings", get(settings_page).post(settings_save))
        .route("/settings/test-mail", post(settings_test_mail))
        .route("/settings/history", post(settings_history))
        .route("/settings/promote", post(settings_promote))
        .route("/settings/bundle", post(settings_bundle))
        .route("/settings/emergency-kit", post(settings_kit))
        .route("/p/banner", get(banner))
        .route("/p/cron", get(cron_hint_json))
        .route("/p/rclone-conf", get(rclone_conf_plain))
        .route("/logout", post(logout))
        .route_layer(middleware::from_fn_with_state(st.clone(), require_login));
    Router::new()
        .merge(protected)
        .route("/login", get(login_page).post(login))
        .route("/static/{*file}", get(static_file))
        .route("/ca.pem", get(ca_pem))
        .with_state(st)
}

// ------------------------------------------------------------------ Basics

pub struct WebError(String);

impl<E: std::fmt::Display> From<E> for WebError {
    fn from(e: E) -> Self {
        WebError(format!("{e:#}"))
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        tracing::warn!("web error: {}", self.0);
        let page = ErrorTpl { nav: "", msg: self.0 };
        (StatusCode::INTERNAL_SERVER_ERROR, Html(page.render().unwrap_or_default())).into_response()
    }
}

type WebResult<T = Response> = Result<T, WebError>;

fn html(t: impl Template) -> WebResult {
    Ok(Html(t.render()?).into_response())
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A notification for htmx responses; app.js moves it into the toast stack.
fn toast(class: &str, escaped_msg: &str) -> Response {
    Html(format!(r#"<div class="toast {class}" role="status">{escaped_msg}</div>"#)).into_response()
}

fn back(path: &str, ok: Option<&str>, err: Option<&str>) -> Response {
    let mut url = path.to_string();
    let sep = if url.contains('?') { '&' } else { '?' };
    if let Some(m) = ok {
        url.push_str(&format!("{sep}msg={}", enc(m)));
    } else if let Some(e) = err {
        url.push_str(&format!("{sep}err={}", enc(e)));
    }
    Redirect::to(&url).into_response()
}

#[derive(Deserialize, Default)]
struct Flash {
    msg: Option<String>,
    err: Option<String>,
    /// Target whose snapshots `msg` links to (node page only, see [`with_snapshots_link`]).
    kept: Option<String>,
}

/// Adds a link to the snapshots on `target` to the message that `path` (a redirect to the node
/// page by [`back`]) shows.
fn with_snapshots_link(mut r: Response, target: &str) -> Response {
    let to = r.headers().get(header::LOCATION).and_then(|l| l.to_str().ok());
    if let Some(to) = to.and_then(|l| HeaderValue::from_str(&format!("{l}&kept={}", enc(target))).ok()) {
        r.headers_mut().insert(header::LOCATION, to);
    }
    r
}

fn cookie_token(h: &HeaderMap) -> Option<String> {
    h.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == auth::COOKIE).then(|| v.to_string())
    })
}

/// POST requests a standby or fenced server still accepts.
fn allowed_when_passive(path: &str) -> bool {
    matches!(
        path,
        "/logout" | "/settings/promote" | "/settings/test-mail" | "/settings/bundle" | "/settings/emergency-kit"
    ) || (path.starts_with("/nodes/") && path.ends_with("/poll"))
}

async fn require_login(AxState(st): AxState<State>, req: Request, next: Next) -> Response {
    match cookie_token(req.headers()) {
        Some(t) if st.sessions.valid(&t) => {
            if req.method() == axum::http::Method::POST
                && st.mode() != crate::role::Mode::Active
                && !allowed_when_passive(req.uri().path())
            {
                let msg = format!("This server is {} – make changes on the active server", st.mode().label());
                if req.headers().contains_key("hx-request") {
                    return toast("err", &msg);
                }
                return back("/settings", None, Some(&msg));
            }
            next.run(req).await
        }
        _ => {
            if req.headers().contains_key("hx-request") {
                let mut r = StatusCode::UNAUTHORIZED.into_response();
                r.headers_mut().insert("HX-Redirect", HeaderValue::from_static("/login"));
                r
            } else {
                Redirect::to("/login").into_response()
            }
        }
    }
}

fn fmt_time(t: Option<DateTime<Utc>>) -> String {
    let Some(t) = t else { return "–".into() };
    let l = t.with_timezone(&Local);
    if l.date_naive() == Local::now().date_naive() {
        l.format("today %H:%M").to_string()
    } else {
        l.format("%m-%d %H:%M").to_string()
    }
}

fn fmt_ago(t: Option<DateTime<Utc>>) -> String {
    let Some(t) = t else { return "never".into() };
    let s = (Utc::now() - t).num_seconds().max(0);
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=172_799 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86400),
    }
}

fn fmt_secs(s: u64) -> String {
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min", s / 60),
        _ => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

/// A point in time for the UI: rendered as a relative time ("12 s ago", "in 3 h") inside a
/// `<time>` element whose tooltip shows the exact local time. The output is HTML (it only
/// contains formatted numbers), so templates print it without escaping.
#[derive(Clone, Copy, Default)]
struct When {
    t: Option<DateTime<Utc>>,
    /// A schedule's next run: a time in the past means "due now", not "x ago".
    next: bool,
}

impl When {
    fn at(t: Option<DateTime<Utc>>) -> Self {
        When { t, next: false }
    }
    fn next(t: Option<DateTime<Utc>>) -> Self {
        When { t, next: true }
    }
}

/// Relative description of `t` as seen from `now`.
fn fmt_rel(t: DateTime<Utc>, now: DateTime<Utc>, next: bool) -> String {
    let d = (t - now).num_seconds();
    let unit = |s: i64| match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min", s / 60),
        3600..=86_399 => format!("{} h", s / 3600),
        86_400..=172_799 => "1 day".into(),
        _ => format!("{} days", s / 86_400),
    };
    match d {
        _ if next && d <= 0 => "due now".into(),
        -9..=9 => "just now".into(),
        _ if d < 0 => format!("{} ago", unit(-d)),
        _ => format!("in {}", unit(d)),
    }
}

impl std::fmt::Display for When {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(t) = self.t else { return f.write_str("–") };
        let l = t.with_timezone(&Local);
        write!(
            f,
            r#"<time datetime="{}" title="{}">{}</time>"#,
            t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            l.format("%a %Y-%m-%d %H:%M:%S"),
            fmt_rel(t, Utc::now(), self.next)
        )
    }
}

impl askama::filters::HtmlSafe for When {}

fn status_label(s: Option<JobStatus>) -> (&'static str, &'static str) {
    match s {
        Some(JobStatus::Success) => ("ok", "ok"),
        Some(JobStatus::Warning) => ("warning", "warn"),
        Some(JobStatus::Failed) => ("failed", "err"),
        Some(JobStatus::Interrupted) => ("interrupted", "warn"),
        Some(JobStatus::Cancelled) => ("cancelled", "muted"),
        Some(JobStatus::Running) => ("running", "run"),
        None => ("–", "muted"),
    }
}

fn online(n: &NodeRow) -> bool {
    n.last_contact.is_some_and(|t| (Utc::now() - t).num_seconds() < crate::ONLINE_SECS) && n.last_error.is_none()
}

// ------------------------------------------------------------------ View models

struct NodeView {
    id: String,
    name: String,
    os: String,
    /// Version of the agent, as it last reported it (empty: not yet).
    version: String,
    icon: &'static str,
    addr: String,
    online: bool,
    last_contact: When,
    error: String,
    sync: String,
    sync_class: &'static str,
    /// Enabled plans; ok, bad (failing) and overdue don't overlap.
    plans_ok: usize,
    plans_bad: usize,
    plans_overdue: usize,
    plans: Vec<PlanSummary>,
    running: Vec<RunView>,
    /// Last runs, oldest first, padded to [`HISTORY_LEN`] (dashboard strip).
    history: Vec<HistCell>,
}

/// Health of an enabled plan, shared by the dashboard totals and the node inspector.
struct PlanSummary {
    name: String,
    target: String,
    last_success: When,
    status: &'static str,
    class: &'static str,
}

/// Number of runs shown in a node's history strip.
const HISTORY_LEN: usize = 14;

/// One cell of the run-history strip.
struct HistCell {
    class: &'static str,
    title: String,
}

/// Key figures at the top of the dashboard.
#[derive(Default)]
struct Kpis {
    online: usize,
    paired: usize,
    offline_note: String,
    plans_ok: usize,
    plans_total: usize,
    plans_bad: usize,
    plans_overdue: usize,
    uploaded_value: String,
    uploaded_unit: String,
    uploaded_note: String,
    oldest_value: String,
    oldest_unit: &'static str,
    oldest_note: String,
}

struct RunView {
    job_id: i64,
    plan: String,
    target: String,
    /// `None`: nothing to count yet (the bar shows activity instead).
    percent: Option<String>,
    /// What the percentage counts, after the "%".
    percent_of: &'static str,
    detail: String,
    speed: Option<String>,
    chart: Option<RateChart>,
    initial: bool,
    cancelling: bool,
    /// What stopping the job does (text of the confirm dialog).
    stop_note: &'static str,
}

/// SVG coordinates of the readings between the first and most recent poll.
/// Keep real time intervals even when a manual poll interrupts the usual cadence.
struct RateChart {
    points: String,
    span: String,
    peak: String,
}

fn rate_chart(samples: &[(i64, f64)]) -> Option<RateChart> {
    let span = samples.last()?.0 - samples.first()?.0;
    if span <= 0 {
        return None;
    }
    let peak = samples.iter().map(|(_, v)| *v).fold(0.0, f64::max);
    let points = samples
        .iter()
        .map(|(t, v)| {
            let x = 600.0 * (t - samples[0].0) as f64 / span as f64;
            let y = if peak > 0.0 { 80.0 - 76.0 * v / peak } else { 80.0 };
            format!("{x:.1},{y:.1}")
        })
        .collect::<Vec<_>>()
        .join(" ");
    Some(RateChart { points, span: fmt_secs(span as u64), peak: format!("{peak:.1} Mbit/s") })
}

struct PlanView {
    name: String,
    source: String,
    target: String,
    schedule: String,
    /// Raw cron expression (tooltip); empty for non-cron schedules.
    schedule_tip: String,
    conditions: String,
    last_success: When,
    status: &'static str,
    status_class: &'static str,
    next_due: When,
    note: String,
    enabled: bool,
}

struct JobView {
    id: i64,
    plan: String,
    trigger: String,
    start: When,
    duration: String,
    status: &'static str,
    status_class: &'static str,
    new_files: String,
    uploaded: String,
    mbit: String,
    retries: u32,
    snapshot: String,
    /// Browse link for the snapshot; empty if there is none.
    snapshot_href: String,
    /// The snapshot went when the backups of its plan were deleted.
    snapshot_deleted: bool,
    /// Plan or task key, for the "show only this plan" filter.
    plan_key: String,
    error: String,
    detail: String,
}

struct MaintView {
    kind: &'static str,
    label: &'static str,
    target: String,
    schedule: String,
    schedule_tip: String,
    last_success: When,
    status: &'static str,
    status_class: &'static str,
    next_due: When,
    note: String,
}

struct EventView {
    seq: i64,
    time: When,
    text: String,
}

struct AlertView {
    kind: String,
    node_id: String,
    node: String,
    message: String,
    since: When,
}

impl AlertView {
    fn title(&self) -> &str {
        match self.kind.as_str() {
            "failed" => "Backup failed",
            "overdue" => "Backup overdue",
            "unreachable" => "Node unreachable",
            "remote" => "Remote missing",
            "config" => "Configuration rejected",
            "rclone" => "Token refresh failed",
            "cert" => "Certificate alert",
            "version" => "restic update required",
            "delete" => "Deletion failed",
            "server" => "Server alert",
            other => other,
        }
    }
}

struct SimpleNode {
    id: String,
    name: String,
    os: String,
    icon: &'static str,
    addr: String,
    seen: When,
    fleet: String,
}

fn sync_state(n: &NodeRow, epoch: u64) -> (String, &'static str) {
    if n.config_rev == 0 {
        ("configured locally".into(), "muted")
    } else if n.managed && n.applied_rev == n.config_rev && n.applied_epoch == epoch {
        (format!("up to date (rev {})", n.config_rev), "ok")
    } else {
        (format!("pending (rev {} → {})", n.applied_rev, n.config_rev), "warn")
    }
}

fn node_view(st: &State, n: &NodeRow) -> NodeView {
    let epoch = st.db.epoch().unwrap_or(1);
    let (sync, sync_class) = sync_state(n, epoch);
    let (mut ok, mut bad, mut overdue) = (0, 0, 0);
    let mut plans = Vec::new();
    let mut running = Vec::new();
    if let Some(s) = &n.status {
        for p in plan_defs(st, n).into_iter().filter(|p| p.enabled) {
            let ps = plan_status(n, &p);
            let last_success = ps.and_then(|x| x.last_success);
            let (status, class) =
                if ps.is_some_and(|x| x.consecutive_failures > 0 || x.last_status == Some(JobStatus::Failed)) {
                    bad += 1;
                    ("Failed", "err")
                } else if crate::alerts::is_overdue(&st.db, n, &p, last_success) {
                    overdue += 1;
                    ("Overdue", "warn")
                } else if last_success.is_some() {
                    ok += 1;
                    ("Healthy", "ok")
                } else {
                    ("Pending", "muted")
                };
            plans.push(PlanSummary {
                name: p.name,
                target: p.target,
                last_success: When::at(last_success),
                status,
                class,
            });
        }
        running = s.agent.running.iter().map(run_view).collect();
    }
    let online = online(n);
    let history = history_cells(st, n, if online { running.len() } else { 0 });
    NodeView {
        id: n.id.clone(),
        name: n.display_name().to_string(),
        os: os_label(&n.os).into(),
        version: n.version.clone(),
        icon: os_icon(&n.os),
        addr: n.static_addr.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| n.addrs.join(", ")),
        online,
        last_contact: When::at(n.last_contact),
        error: n.last_error.clone().unwrap_or_default(),
        sync,
        sync_class,
        plans_ok: ok,
        plans_bad: bad,
        plans_overdue: overdue,
        plans,
        running,
        history,
    }
}

fn os_label(os: &str) -> &str {
    match os {
        "macos" => "macOS",
        "linux" => "Linux",
        "windows" => "Windows",
        _ => os,
    }
}

/// Icon for the node's operating system (`#i-…` in base.html).
fn os_icon(os: &str) -> &'static str {
    match os {
        "macos" => "laptop",
        "windows" => "monitor",
        _ => "server",
    }
}

/// Run-history strip: the last finished runs plus the ones running now, oldest first,
/// left-padded with empty cells so all strips line up.
fn history_cells(st: &State, n: &NodeRow, running: usize) -> Vec<HistCell> {
    let running = running.min(HISTORY_LEN);
    let jobs = st.db.recent_jobs(&n.id, HISTORY_LEN - running).unwrap_or_default();
    history_from(&jobs, running)
}

/// `jobs` newest first (as the DB returns them), `running` = jobs running right now.
fn history_from(jobs: &[JobRecord], running: usize) -> Vec<HistCell> {
    let mut cells: Vec<HistCell> = jobs
        .iter()
        .rev()
        .map(|j| {
            let (label, class) = status_label(Some(j.status));
            let what =
                if j.kind == JobKind::Backup { j.plan.clone() } else { format!("{} {}", j.kind.label(), j.target) };
            HistCell { class, title: format!("{what} · {label} · {}", fmt_time(Some(j.started_at))) }
        })
        .collect();
    cells.extend((0..running).map(|_| HistCell { class: "run", title: "running now".into() }));
    let pad = HISTORY_LEN.saturating_sub(cells.len());
    cells.splice(0..0, (0..pad).map(|_| HistCell { class: "none", title: "no run".into() }));
    cells
}

/// Splits a duration since `t` into a number and a unit for a KPI tile.
fn age_parts(t: DateTime<Utc>) -> (String, &'static str) {
    let s = (Utc::now() - t).num_seconds().max(0);
    match s {
        0..=3599 => ((s / 60).to_string(), "min"),
        3600..=172_799 => ((s / 3600).to_string(), "h"),
        _ => ((s / 86400).to_string(), "days"),
    }
}

fn kpis(st: &State, views: &[NodeView]) -> Kpis {
    let offline: Vec<&str> = views.iter().filter(|v| !v.online).map(|v| v.name.as_str()).collect();
    let offline_note = match offline.len() {
        0 if views.is_empty() => "no nodes paired yet".into(),
        0 => "all nodes reachable".into(),
        1..=2 => format!("{} offline", offline.join(", ")),
        k => format!("{k} nodes offline"),
    };
    let plans_ok = views.iter().map(|v| v.plans_ok).sum();
    let plans_bad: usize = views.iter().map(|v| v.plans_bad).sum();
    let plans_overdue = views.iter().map(|v| v.plans_overdue).sum();
    let plans_total = views.iter().map(|v| v.plans.len()).sum();

    let jobs = st.db.jobs_since(Utc::now() - chrono::Duration::hours(24)).unwrap_or_default();
    let backups: Vec<&JobRecord> = jobs.iter().filter(|j| j.kind == JobKind::Backup).collect();
    let bytes: u64 = backups.iter().filter_map(|j| j.data_added_packed.or(j.data_added)).sum();
    let (uploaded_value, uploaded_unit) = match skytender_agent::fmt_bytes(bytes).split_once(' ') {
        Some((v, u)) => (v.to_string(), u.to_string()),
        None => (skytender_agent::fmt_bytes(bytes), String::new()),
    };
    let failed = backups.iter().filter(|j| j.status == JobStatus::Failed).count();
    let mut uploaded_note = format!("{} run{}", backups.len(), if backups.len() == 1 { "" } else { "s" });
    if failed > 0 {
        uploaded_note += &format!(" · {failed} failed");
    }

    // The enabled backup plan whose last success lies furthest back ("never" wins).
    let oldest = views.iter().flat_map(|n| n.plans.iter().map(move |p| (n, p))).min_by_key(|(_, p)| p.last_success.t);
    let (oldest_value, oldest_unit, oldest_note) = match oldest {
        None => ("–".into(), "", "no backup plans".into()),
        Some((node, plan)) => {
            let (v, u) = plan.last_success.t.map(age_parts).unwrap_or_else(|| ("never".into(), ""));
            (v, u, format!("{} / {}", node.name, plan.name))
        }
    };
    Kpis {
        online: views.len() - offline.len(),
        paired: views.len(),
        offline_note,
        plans_ok,
        plans_total,
        plans_bad,
        plans_overdue,
        uploaded_value,
        uploaded_unit,
        uploaded_note,
        oldest_value,
        oldest_unit,
        oldest_note,
    }
}

fn run_view(r: &skytender_proto::status::RunningJob) -> RunView {
    let percent = |p: &skytender_proto::status::Progress| Some(format!("{:.0}", p.percent_done * 100.0));
    let (percent, detail) = match &r.progress {
        Some(p) => match &p.step {
            Some(step) if p.total_files > 0 => (
                percent(p),
                format!("{step} · {} / {} · running for {}", p.files_done, p.total_files, fmt_secs(p.seconds_elapsed)),
            ),
            Some(step) => (None, format!("{step} … · running for {}", fmt_secs(p.seconds_elapsed))),
            None => (
                percent(p),
                format!(
                    "{} / {} · running for {}",
                    skytender_agent::fmt_bytes(p.bytes_done),
                    skytender_agent::fmt_bytes(p.total_bytes),
                    fmt_secs(p.seconds_elapsed)
                ),
            ),
        },
        None => (None, "starting …".into()),
    };
    let step = r.progress.as_ref().and_then(|p| p.step.as_ref());
    let (percent, detail) = match (r.kind, &r.progress) {
        _ if !r.cancelling => (percent, detail),
        // the data uploaded so far is being removed, step by step
        (JobKind::Backup, Some(_)) if step.is_some() => (percent, format!("cancelling – {detail}")),
        (JobKind::Backup, Some(_)) => (None, "cancelling – stopping the upload …".into()),
        // agents that don't report the steps
        (JobKind::Backup, None) => (None, "cancelling – removing the data uploaded so far from the target …".into()),
        _ => (None, "cancelling …".into()),
    };
    let plan = match r.kind {
        JobKind::Backup => r.plan.clone(),
        JobKind::Delete => format!("{} of {}", r.kind.label(), deleted_plan(&r.plan)),
        _ => r.kind.label().to_string(),
    };
    RunView {
        job_id: r.job_id,
        plan,
        target: r.target.clone(),
        percent,
        percent_of: if r.kind == JobKind::Backup && step.is_none() { " read" } else { "" },
        detail,
        speed: r
            .progress
            .as_ref()
            .filter(|_| !r.cancelling && step.is_none())
            .and_then(|p| p.transfer.as_ref())
            .map(skytender_agent::fmt_transfer),
        chart: None,
        initial: r.initial,
        cancelling: r.cancelling,
        stop_note: stop_note(r.kind),
    }
}

/// Plan name from the key of a [`JobKind::Delete`] job (`delete:<plan>`).
fn deleted_plan(key: &str) -> &str {
    key.strip_prefix("delete:").unwrap_or(key)
}

/// Is the node deleting the plan's backups on the target right now?
fn being_deleted(n: &NodeRow, plan: &str, target: &str) -> bool {
    let mut running = n.status.iter().flat_map(|s| &s.agent.running);
    running.any(|r| r.kind == JobKind::Delete && deleted_plan(&r.plan) == plan && r.target == target)
}

fn stop_note(kind: JobKind) -> &'static str {
    match kind {
        JobKind::Backup => {
            "restic stops, and the data this run has uploaded so far is removed from the target. \
             No snapshot is created; the next run starts over. Removing the data needs exclusive \
             access to the repo and can take a few minutes."
        }
        JobKind::Restore => "restic stops. Files restored so far stay in the destination folder.",
        JobKind::Delete => {
            "restic stops and doesn't try again. Backups it has already removed are gone; their space \
             is freed when the target is next cleaned up."
        }
        _ => "restic stops. The repo stays consistent; the next run does the work.",
    }
}

/// The node's plans: the server-side definitions; for unmanaged nodes, the agent's own. A managed
/// agent may still have plans that were deleted here and that it hasn't been told about yet.
fn plan_defs(st: &State, n: &NodeRow) -> Vec<Plan> {
    let plans = st.db.plans(&n.id).unwrap_or_default();
    if plans.is_empty() && !n.managed {
        n.status.as_ref().map(|s| s.config.plans.clone()).unwrap_or_default()
    } else {
        plans
    }
}

/// What the agent last reported about a plan (`None`: it didn't have it yet).
fn plan_status<'a>(n: &'a NodeRow, p: &Plan) -> Option<&'a skytender_proto::status::PlanStatus> {
    n.status.as_ref()?.agent.plans.iter().find(|x| x.kind == JobKind::Backup && x.name == p.name)
}

fn plan_views(st: &State, n: &NodeRow) -> Vec<PlanView> {
    let status = n.status.as_ref();
    let mut out = Vec::new();
    for p in plan_defs(st, n) {
        let ps = plan_status(n, &p);
        let running = status.is_some_and(|s| s.agent.running.iter().any(|r| r.plan == p.name));
        let (mut label, mut class) =
            if running { ("running", "run") } else { status_label(ps.and_then(|x| x.last_status)) };
        let mut note = Vec::new();
        if status.is_some() && crate::alerts::is_overdue(&st.db, n, &p, ps.and_then(|x| x.last_success)) {
            // a failure or the current run says more than "overdue"
            if matches!(class, "ok" | "muted") {
                (label, class) = ("overdue", "warn");
            } else {
                note.push("overdue".to_string());
            }
        }
        if ps.is_none() {
            note.push("not on the node yet".to_string());
        }
        if let Some(x) = ps {
            if x.consecutive_failures > 0 {
                note.push(format!("{} failures in a row", x.consecutive_failures));
            }
            if let Some(b) = &x.blocked_by {
                note.push(b.clone());
            }
            if x.queued {
                note.push("queued".into());
            }
        }
        let (schedule, schedule_tip) = schedule_text(&p.schedule.describe());
        out.push(PlanView {
            name: p.name.clone(),
            source: p.source.clone(),
            target: p.target.clone(),
            schedule,
            schedule_tip,
            conditions: p.conditions.describe(),
            last_success: When::at(ps.and_then(|x| x.last_success)),
            status: label,
            status_class: class,
            next_due: When::next(ps.and_then(|x| x.next_due)),
            note: note.join(", "),
            enabled: p.enabled,
        });
    }
    out
}

/// Splits a schedule description (`Schedule::describe`, also as reported by
/// agents) into display text and tooltip: cron schedules read as plain English
/// and keep the expression as tooltip; anything else is shown as is.
fn schedule_text(describe: &str) -> (String, String) {
    if let Some(expr) = describe.strip_prefix("cron \"").and_then(|s| s.strip_suffix('"'))
        && let Some(text) = skytender_proto::cron::describe(expr)
    {
        return (text, describe.to_string());
    }
    (describe.to_string(), String::new())
}

/// A bare cron expression for overviews: plain English with the expression as
/// tooltip, or the expression itself (no tooltip) if it can't be described.
fn cron_text(expr: &str) -> (String, String) {
    match skytender_proto::cron::describe(expr) {
        Some(text) => (text, expr.to_string()),
        None => (expr.to_string(), String::new()),
    }
}

/// The line under a cron input in the edit forms: the expression in plain
/// English, or why it doesn't parse. Rendered with the form and updated by
/// `app.js` (via `/p/cron`) while the user types.
#[derive(serde::Serialize)]
pub(crate) struct CronHint {
    /// `ok`, `err` or empty (field empty).
    pub class: &'static str,
    pub text: String,
}

/// `empty` is shown for an empty field (e.g. "Off" for maintenance tasks).
pub(crate) fn cron_hint(expr: &str, empty: &str) -> CronHint {
    let expr = expr.trim();
    if expr.is_empty() {
        return CronHint { class: "", text: empty.to_string() };
    }
    // Same parser the agent schedules with, so "valid" here means it will run.
    match expr.parse::<croner::Cron>() {
        Err(e) => {
            // croner prefixes its category ("Invalid pattern: …", "Component error: …").
            let e = e.to_string();
            let why = e.rsplit(": ").next().unwrap_or(&e).trim_end_matches('.');
            CronHint { class: "err", text: format!("Invalid: {why}") }
        }
        Ok(_) => CronHint {
            class: "ok",
            text: skytender_proto::cron::describe(expr).unwrap_or_else(|| "Valid cron expression".to_string()),
        },
    }
}

#[derive(Deserialize)]
struct CronQuery {
    #[serde(default)]
    expr: String,
    #[serde(default)]
    empty: String,
}

async fn cron_hint_json(Query(q): Query<CronQuery>) -> axum::Json<CronHint> {
    axum::Json(cron_hint(&q.expr, &q.empty))
}

fn maint_views(n: &NodeRow) -> Vec<MaintView> {
    let Some(s) = &n.status else { return vec![] };
    s.agent
        .plans
        .iter()
        .filter(|t| t.kind.is_maintenance())
        .map(|t| {
            let running = s.agent.running.iter().any(|r| r.plan == t.name);
            let (status, status_class) = if running { ("running", "run") } else { status_label(t.last_status) };
            let mut note = Vec::new();
            if let Some(b) = &t.blocked_by {
                note.push(b.clone());
            }
            if t.queued {
                note.push("queued".into());
            }
            let (schedule, schedule_tip) = schedule_text(&t.schedule);
            MaintView {
                kind: t.kind.as_str(),
                label: t.kind.label(),
                target: t.target.clone(),
                schedule,
                schedule_tip,
                last_success: When::at(t.last_success),
                status,
                status_class,
                next_due: When::next(t.next_due),
                note: note.join(", "),
            }
        })
        .collect()
}

/// Targets with backups of a node (for snapshot links): those its plans use, and those kept
/// without a plan (second list).
fn node_targets(st: &State, n: &NodeRow) -> (Vec<String>, Vec<String>) {
    let mut t: Vec<String> = plan_defs(st, n).into_iter().map(|p| p.target).collect();
    let mut kept = st.db.kept_targets(&n.id).unwrap_or_default();
    kept.retain(|k| !t.contains(k));
    t.sort();
    t.dedup();
    (t, kept)
}

/// Could the plan's target hold backups of this node? Only "no" if that is certain: the server
/// has seen no run with a snapshot, and the agent doesn't have the plan yet or reports, now, that
/// it has never succeeded.
fn may_have_backups(st: &State, n: &NodeRow, p: &Plan) -> WebResult<bool> {
    if st.db.has_snapshot_runs(&n.id, &p.target)? {
        return Ok(true);
    }
    Ok(agent_may_have_run(n, p))
}

/// The agent's part of [`may_have_backups`]: can this plan have made a backup on its target?
fn agent_may_have_run(n: &NodeRow, p: &Plan) -> bool {
    let Some(s) = &n.status else { return true };
    s.agent.running.iter().any(|r| r.plan == p.name && r.target == p.target)
        || s.agent
            .plans
            .iter()
            .any(|x| x.name == p.name && x.target == p.target && (x.last_success.is_some() || !online(n)))
}

/// Percent-encodes `s` for a URL path segment or query value.
fn urlenc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// `deleted`: see [`crate::db::Db::deleted_backups`].
fn job_view(node: &str, j: &JobRecord, deleted: &HashMap<(String, String), DateTime<Utc>>) -> JobView {
    let (status, status_class) = status_label(Some(j.status));
    let has_snapshot = j.kind == JobKind::Backup && j.snapshot_id.is_some();
    let snapshot_deleted =
        has_snapshot && deleted.get(&(j.plan.clone(), j.target.clone())).is_some_and(|until| j.started_at <= *until);
    JobView {
        id: j.id,
        plan: match j.kind {
            JobKind::Backup => j.plan.clone(),
            JobKind::Delete => format!("{} · {}", j.kind.label(), deleted_plan(&j.plan)),
            _ => format!("{} · {}", j.kind.label(), j.target),
        },
        trigger: format!("{}{}", trigger_label(j.trigger), if j.initial { " · initial backup" } else { "" }),
        start: When::at(Some(j.started_at)),
        duration: j.duration_secs.map(|s| fmt_secs(s as u64)).unwrap_or_else(|| "–".into()),
        status,
        status_class,
        new_files: j.files_new.map(|n| n.to_string()).unwrap_or_else(|| "–".into()),
        uploaded: j.data_added_packed.or(j.data_added).map(skytender_agent::fmt_bytes).unwrap_or_else(|| "–".into()),
        mbit: j.upload_mbit_s().map(|m| format!("{m:.0}")).unwrap_or_else(|| "–".into()),
        retries: j.retries,
        snapshot: j.snapshot_id.as_deref().map(|s| s[..s.len().min(8)].to_string()).unwrap_or_else(|| "–".into()),
        snapshot_href: match (&j.snapshot_id, j.kind) {
            (Some(s), JobKind::Backup) if !j.target.is_empty() && !snapshot_deleted => {
                format!("/nodes/{node}/targets/{}/snapshots/{}?path=/", urlenc(&j.target), urlenc(s))
            }
            _ => String::new(),
        },
        snapshot_deleted,
        plan_key: if j.kind == JobKind::Restore { crate::db::restore_filter_key(&j.target) } else { j.plan.clone() },
        error: j.error.clone().unwrap_or_default(),
        detail: j.detail.clone().unwrap_or_default(),
    }
}

fn trigger_label(t: skytender_proto::status::Trigger) -> &'static str {
    use skytender_proto::status::Trigger::*;
    match t {
        Schedule => "schedule",
        CatchUp => "catch-up",
        Retry => "retry",
        Manual => "manual",
    }
}

fn event_view(e: &Event) -> EventView {
    let text = match &e.kind {
        EventKind::AgentStarted { version, .. } => format!("Agent {version} started"),
        EventKind::AgentStopping => "Agent stopped".into(),
        EventKind::ConfigLoaded { rev, epoch, plans } => {
            format!("Configuration loaded (rev {rev}, epoch {epoch}, {plans} plans)")
        }
        EventKind::ConfigRejected { error } => format!("Configuration rejected: {error}"),
        EventKind::Woke { slept_secs } => format!("Woke from sleep ({})", fmt_secs(*slept_secs)),
        EventKind::JobStarted { plan, trigger, initial, job_kind, target, .. } => match job_kind {
            JobKind::Backup => {
                format!(
                    "{plan}: started ({}{})",
                    trigger_label(*trigger),
                    if *initial { ", initial backup" } else { "" }
                )
            }
            JobKind::Delete => format!("Deleting the backups of {} on {target}: started", deleted_plan(plan)),
            k => format!("{} {target}: started ({})", k.label(), trigger_label(*trigger)),
        },
        EventKind::JobFinished { job } => {
            let what = match job.kind {
                JobKind::Backup => job.plan.clone(),
                JobKind::Delete => format!("Deleting the backups on {}", job.target),
                _ => format!("{} {}", job.kind.label(), job.target),
            };
            let detail = job.detail.as_deref().map(|d| format!(" – {d}")).unwrap_or_default();
            format!("{what}: {}{detail}", status_label(Some(job.status)).0)
        }
        EventKind::RepoInitialized { target, .. } => format!("Repo created on {target}"),
        EventKind::Paired { fleet } => format!("Paired (fleet {fleet})"),
        EventKind::PasswordGenerated { target, path } => {
            format!("Repo password for {target} generated ({path}) – back it up!")
        }
    };
    EventView { seq: e.seq, time: When::at(Some(e.ts)), text }
}

fn alert_views(st: &State, nodes: &[NodeRow]) -> Vec<AlertView> {
    let names: HashMap<_, _> = nodes.iter().map(|n| (&n.id, n.display_name())).collect();
    crate::alerts::open(st)
        .into_iter()
        .map(|a| AlertView {
            kind: a.kind.clone(),
            node: a.node_id.as_ref().and_then(|i| names.get(i).copied()).unwrap_or_default().into(),
            node_id: a.node_id.unwrap_or_default(),
            message: a.message,
            since: When::at(Some(a.raised_at)),
        })
        .collect()
}

// ------------------------------------------------------------------ Templates

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorTpl {
    nav: &'static str,
    msg: String,
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginTpl {
    nav: &'static str,
    err: String,
}

#[derive(Template)]
#[template(path = "dashboard_body.html")]
struct DashboardBody {
    kpis: Kpis,
    alerts: Vec<AlertView>,
    paired: Vec<NodeView>,
    pending: Vec<SimpleNode>,
    foreign: Vec<SimpleNode>,
}

impl DashboardBody {
    /// Start with the most recent node alert, then a failing or overdue plan, then an active job.
    fn initial_node(&self) -> &str {
        let find = |a: &AlertView| self.paired.iter().find(|n| n.id == a.node_id);
        self.alerts
            .iter()
            .find_map(find)
            .or_else(|| self.paired.iter().find(|n| n.plans_bad + n.plans_overdue > 0))
            .or_else(|| self.paired.iter().find(|n| n.online && !n.running.is_empty()))
            .or_else(|| self.paired.first())
            .map_or("", |n| n.id.as_str())
    }
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct DashboardTpl {
    nav: &'static str,
    flash: Flash,
    body: String,
}

#[derive(Template)]
#[template(path = "node_body.html")]
struct NodeBody {
    node: NodeView,
    /// Restores that wait for maintenance: (target, destination, requested).
    waiting: Vec<(String, String, When)>,
    plans: Vec<PlanView>,
    maint: Vec<MaintView>,
    targets: Vec<String>,
    /// Targets that no plan uses any more, but with backups that were kept.
    kept_targets: Vec<String>,
    jobs: Vec<JobView>,
    /// Current page of runs (1 = newest) and total number of pages.
    runs_page: usize,
    runs_pages: usize,
    /// All runs of the Node, whatever the filter.
    runs_total: usize,
    /// "Page 2 of 4 · 36 of 912 runs · 876 unchanged hidden"
    runs_summary: String,
    /// Problem runs in the last 7 days (shown as a hint unless already filtered for them).
    runs_problems: usize,
    filter: RunsQuery,
    /// (key, label) of the plans and tasks to filter by.
    filter_plans: Vec<(String, String)>,
    /// Shown next to the collapsible "Maintenance & Snapshots" heading, so a failing or
    /// running task is visible while the section is closed: (badge class, text).
    maint_badge: Option<(&'static str, String)>,
}

/// List items of the "Events" column on the node page: a page of events, newest first, with
/// a "Load older" item at the end while there are more; for a refresh (`after`) only the new ones.
#[derive(Template)]
#[template(path = "node_events.html")]
struct NodeEvents {
    events: Vec<EventView>,
    /// Sequence number to load older events from ("Load older"), if there are any.
    older: Option<i64>,
    /// Show "No events …" when the list is empty (not for a refresh).
    placeholder: bool,
    /// Run starts and ends are included.
    runs: bool,
}

/// Events shown per page in the "Events" column.
const EVENTS_PER_PAGE: usize = 30;
/// Most events a refresh adds at once (more only after a long time asleep; the rest stay in
/// the database and come back with a reload).
const EVENTS_REFRESH_MAX: usize = 200;

/// Query of `/p/nodes/{id}/events`: `before` = next page down, `after` = refresh,
/// `runs=1` = include run starts and ends.
#[derive(Deserialize, Default)]
#[serde(default)]
struct EventsQuery {
    before: Option<i64>,
    after: Option<i64>,
    runs: String,
}

/// Runs per page in "Recent runs", unless the page asks for one of [`RUNS_PER_PAGE_CHOICES`].
const RUNS_PER_PAGE: usize = 10;
const RUNS_PER_PAGE_CHOICES: [usize; 4] = [10, 25, 50, 100];

/// View state of "Recent runs": the page and the filter bar. Empty fields mean "any".
#[derive(Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
struct RunsQuery {
    runs_page: Option<usize>,
    /// "", "problems" or "ok".
    status: String,
    plan: String,
    /// Stored trigger name ("catch_up", …).
    trigger: String,
    /// "", "24h", "7d" or "30d".
    period: String,
    q: String,
    /// "0": hide scheduled backups that found no changes ("Show unchanged" unticked);
    /// anything else lists them (the default).
    unchanged: String,
    per_page: Option<usize>,
}

impl RunsQuery {
    fn per_page(&self) -> usize {
        self.per_page.filter(|n| RUNS_PER_PAGE_CHOICES.contains(n)).unwrap_or(RUNS_PER_PAGE)
    }

    fn show_unchanged(&self) -> bool {
        self.unchanged != "0"
    }

    fn filter(&self, now: DateTime<Utc>) -> crate::db::RunFilter {
        use skytender_proto::status::Trigger::*;
        crate::db::RunFilter {
            statuses: match self.status.as_str() {
                "problems" => PROBLEM_STATUSES.to_vec(),
                "ok" => vec![JobStatus::Success.as_str()],
                _ => vec![],
            },
            plan: (!self.plan.is_empty()).then(|| self.plan.clone()),
            trigger: [Schedule, CatchUp, Retry, Manual].into_iter().map(|t| t.as_str()).find(|t| *t == self.trigger),
            since: match self.period.as_str() {
                "24h" => Some(now - chrono::Duration::hours(24)),
                "7d" => Some(now - chrono::Duration::days(7)),
                "30d" => Some(now - chrono::Duration::days(30)),
                _ => None,
            },
            // A search looks for something specific (a run, a snapshot ID): search all runs.
            hide_unchanged: !self.show_unchanged() && self.q.trim().is_empty(),
            text: Some(self.q.trim().to_string()).filter(|q| !q.is_empty()),
        }
    }
}

/// Runs that need a look: failed, with unreadable files, or interrupted.
const PROBLEM_STATUSES: [&str; 3] = ["failed", "warning", "interrupted"];

/// The node page's line about its configuration, refreshed on its own; also part of `node.html`.
#[derive(Template)]
#[template(path = "node_state.html")]
struct NodeStateTpl {
    node: NodeView,
    managed: bool,
}

#[derive(Template)]
#[template(
    source = r#"<span id="node-online" hx-swap-oob="true" class="dot {% if online %}ok{% else %}warn{% endif %}">{% if online %}Online{% else %}Offline{% endif %}</span>"#,
    ext = "html"
)]
struct NodeOnlineTpl {
    online: bool,
}

#[derive(Template)]
#[template(path = "node.html")]
struct NodeTpl {
    nav: &'static str,
    flash: Flash,
    node: NodeView,
    paired: bool,
    state: &'static str,
    managed: bool,
    sources: Vec<Source>,
    max_parallel: usize,
    static_addr: String,
    remotes: String,
    body: String,
    /// Rendered `node_events.html` (the list items of the "Events" column).
    events: String,
}

impl NodeTpl {
    /// Where the message's link to kept backups leads.
    fn kept_href(&self) -> Option<String> {
        let t = self.flash.kept.as_deref()?;
        Some(format!("/nodes/{}/targets/{}/snapshots", self.node.id, enc(t)))
    }
}

#[derive(Template)]
#[template(path = "source_form.html")]
struct SourceFormTpl {
    nav: &'static str,
    node_id: String,
    node_name: String,
    original: String,
    err: String,
    name: String,
    paths: String,
    excludes: String,
    default_excludes: bool,
    exclude_caches: bool,
    one_file_system: bool,
}

#[derive(Template)]
#[template(path = "plan_form.html")]
struct PlanFormTpl {
    nav: &'static str,
    node_id: String,
    node_name: String,
    original: String,
    err: String,
    /// The node's sources; the form lists each one's paths under the select.
    sources: Vec<Source>,
    /// The source the select starts on (the plan's, else the first one).
    selected_source: String,
    /// Target name and the restic repository URL this node gets on it.
    targets: Vec<(String, String)>,
    /// The target the select starts on (the plan's, else the first one).
    selected_target: String,
    /// Bandwidth settings of the saved plan that the form has no fields for.
    more_bandwidth: Vec<String>,
    f: PlanForm,
    /// What saving would do to existing backups; asks to confirm it (empty: nothing to ask).
    confirm: String,
    /// The new plan takes over the backups of a deleted one; says what that means.
    takes_over: String,
}

/// Target, number of plans, hint about the remote (empty = fine), maintenance
/// lines (label, schedule in plain English, cron expression as tooltip), nodes that
/// keep backups there without a plan.
type TargetRow = (Target, usize, String, Vec<(String, String, String)>, String);

#[derive(Template)]
#[template(path = "targets.html")]
struct TargetsTpl {
    nav: &'static str,
    flash: Flash,
    targets: Vec<TargetRow>,
    rclone: Option<RcloneView>,
}

/// Central rclone.conf for display.
struct RcloneView {
    uploaded: String,
    /// Remote, type, targets using it.
    remotes: Vec<(String, String, String)>,
    /// OAuth tokens refreshed by the server: remote, type, state, badge class, detail.
    tokens: Vec<(String, String, String, &'static str, String)>,
    /// A token has expired and couldn't be refreshed.
    token_error: bool,
    /// Preselected remote in the "new token" form.
    token_default: String,
    /// Text with the current tokens, secrets masked (the edit switch loads the plain text).
    text: String,
    /// Node, state, badge class.
    nodes: Vec<(String, String, &'static str)>,
}

#[derive(Deserialize, Default)]
struct TargetsQuery {
    msg: Option<String>,
    err: Option<String>,
}

#[derive(Template)]
#[template(path = "target_form.html")]
struct TargetFormTpl {
    nav: &'static str,
    original: String,
    err: String,
    /// The saved target's own password file, which the form has no field for (empty: the default).
    password_file: String,
    /// What saving would do to existing backups; asks to confirm it (empty: nothing to ask).
    confirm: String,
    f: TargetForm,
    remotes: Vec<RemoteOption>,
}

/// One entry of the target form's remote dropdown.
struct RemoteOption {
    value: String,
    label: String,
    selected: bool,
}

/// The rclone remote of a target that writes to a directory on the node itself: rclone's
/// built-in local backend, which needs no entry in rclone.conf.
pub(crate) const LOCAL_REMOTE: &str = ":local";

/// The target form's remote dropdown: "local" first, then the remotes of the central
/// rclone.conf. A `current` remote that is neither (removed from rclone.conf, another
/// `:backend`) stays selectable, so saving the form doesn't change it.
fn remote_options(conf: &[crate::rclone::Remote], current: &str) -> Vec<RemoteOption> {
    let mut out = vec![RemoteOption {
        value: LOCAL_REMOTE.into(),
        label: "local (directory on the node)".into(),
        selected: current == LOCAL_REMOTE,
    }];
    out.extend(conf.iter().map(|r| RemoteOption {
        value: r.name.clone(),
        label: if r.kind.is_empty() { r.name.clone() } else { format!("{} ({})", r.name, r.kind) },
        selected: current == r.name,
    }));
    if !current.is_empty() && !out.iter().any(|o| o.selected) {
        out.push(RemoteOption {
            value: current.into(),
            label: format!("{current} (not in rclone.conf)"),
            selected: true,
        });
    }
    out
}

fn target_form(st: &State, original: String, err: String, confirm: String, f: TargetForm) -> WebResult {
    let conf = crate::rclone::load(st)?;
    let conf = conf.as_ref().map(|(c, _)| crate::rclone::remotes(c)).unwrap_or_default();
    let remotes = remote_options(&conf, f.remote.trim());
    let password_file = st.db.target(&original)?.and_then(|t| t.password_file);
    let password_file = password_file.map(|p| p.display().to_string()).unwrap_or_default();
    html(TargetFormTpl { nav: "targets", original, err, password_file, confirm, f, remotes })
}

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsTpl {
    nav: &'static str,
    flash: Flash,
    mode: &'static str,
    passive: bool,
    replica_source: String,
    last_replica: String,
    active_seen: String,
    fenced_by: String,
    secrets: Vec<(String, String, usize)>,
    secrets_missing: Vec<String>,
    smtp: Smtp,
    unreachable_hours: String,
    fallback_minutes: String,
    history_days: String,
    server_id: String,
    fleet: String,
    epoch: u64,
    data: String,
    /// Hostname the UI was accessed under (for command examples)
    host: String,
    recent_alerts: Vec<(String, String, String, String)>,
}

// ------------------------------------------------------------------ Login

async fn login_page() -> WebResult {
    html(LoginTpl { nav: "", err: String::new() })
}

#[derive(Deserialize)]
struct LoginForm {
    password: String,
}

async fn login(AxState(st): AxState<State>, Form(f): Form<LoginForm>) -> WebResult {
    let hash = st.db.setting("admin_hash")?.unwrap_or_default();
    if !auth::verify_password(&f.password, &hash) {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        return html(LoginTpl { nav: "", err: "Wrong password".into() });
    }
    let token = st.sessions.create();
    let mut r = Redirect::to("/").into_response();
    r.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&format!(
            "{}={token}; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=43200",
            auth::COOKIE
        ))?,
    );
    Ok(r)
}

async fn logout(AxState(st): AxState<State>, headers: HeaderMap) -> WebResult {
    if let Some(t) = cookie_token(&headers) {
        st.sessions.remove(&t);
    }
    let mut r = Redirect::to("/login").into_response();
    r.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&format!("{}=; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=0", auth::COOKIE))?,
    );
    Ok(r)
}

/// Server version shown in the sidebar.
pub(crate) fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Short content hash of an embedded file (for ETag and cache busting).
fn asset_hash(c: &rust_embed::EmbeddedFile) -> String {
    c.metadata.sha256_hash()[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// URL of a static file including its content hash (`/static/app.js?v=…`): after an update
/// the URL changes, so the browser is guaranteed to fetch the new file.
pub(crate) fn asset_url(file: &str) -> String {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, String>>> = std::sync::OnceLock::new();
    let mut m = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    m.entry(file.to_string())
        .or_insert_with(|| match Assets::get(file) {
            Some(c) => format!("/static/{file}?v={}", asset_hash(&c)),
            None => format!("/static/{file}"),
        })
        .clone()
}

/// Static files with an ETag (content hash) and `no-cache`: the browser revalidates every
/// time and usually just gets a 304, but right after an update it gets the new file.
async fn static_file(Path(file): Path<String>, headers: HeaderMap) -> Response {
    let Some(c) = Assets::get(&file) else { return StatusCode::NOT_FOUND.into_response() };
    let etag = format!("\"{}\"", asset_hash(&c));
    let cache = [(header::ETAG, etag.clone()), (header::CACHE_CONTROL, "no-cache".to_string())];
    let matches = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag || t.trim() == "*"));
    if matches {
        return (StatusCode::NOT_MODIFIED, cache).into_response();
    }
    let mime = if file.ends_with(".js") {
        "text/javascript"
    } else if file.ends_with(".css") {
        "text/css"
    } else if file.ends_with(".svg") {
        "image/svg+xml"
    } else {
        "application/octet-stream"
    };
    (cache, [(header::CONTENT_TYPE, mime)], c.data.into_owned()).into_response()
}

async fn ca_pem(AxState(st): AxState<State>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/x-pem-file"),
            (header::CONTENT_DISPOSITION, "attachment; filename=\"skytender-fleet-ca.pem\""),
        ],
        st.fleet().ca.cert_pem.clone(),
    )
        .into_response()
}

// ------------------------------------------------------------------ Dashboard

fn dashboard_body(st: &State) -> WebResult<String> {
    let nodes = st.db.nodes()?;
    let simple = |n: &NodeRow| SimpleNode {
        id: n.id.clone(),
        name: n.display_name().to_string(),
        os: os_label(&n.os).into(),
        icon: os_icon(&n.os),
        addr: n.addrs.join(", "),
        seen: When::at(n.last_seen),
        fleet: n.fleet.clone(),
    };
    let mut paired = Vec::new();
    for n in nodes.iter().filter(|n| n.state == NodeState::Paired) {
        let mut view = node_view(st, n);
        if view.online
            && let Some(s) = &n.status
        {
            for (run, job) in view.running.iter_mut().zip(&s.agent.running) {
                if run.speed.is_some() {
                    run.chart = rate_chart(crate::lock(&st.transfers).samples(&n.id, job));
                }
            }
        }
        paired.push(view);
    }
    Ok(DashboardBody {
        kpis: kpis(st, &paired),
        alerts: alert_views(st, &nodes),
        paired,
        pending: nodes.iter().filter(|n| n.state == NodeState::Pending).map(simple).collect(),
        foreign: nodes.iter().filter(|n| n.state == NodeState::Foreign).map(simple).collect(),
    }
    .render()?)
}

async fn dashboard(AxState(st): AxState<State>, Query(flash): Query<Flash>) -> WebResult {
    html(DashboardTpl { nav: "dashboard", flash, body: dashboard_body(&st)? })
}

async fn dashboard_partial(AxState(st): AxState<State>) -> WebResult {
    Ok(Html(dashboard_body(&st)?).into_response())
}

// ------------------------------------------------------------------ Node

fn load_node(st: &State, id: &str) -> WebResult<NodeRow> {
    st.db.node(id)?.ok_or_else(|| WebError(format!("Unknown node {id}")))
}

fn node_body(st: &State, n: &NodeRow, q: &RunsQuery) -> WebResult<String> {
    use crate::db::RunFilter;
    let now = Utc::now();
    let filter = q.filter(now);
    let runs_total = st.db.job_count(&n.id, &RunFilter::default())?;
    let shown = st.db.job_count(&n.id, &filter)?;
    let hidden = if filter.hide_unchanged {
        st.db.job_count(&n.id, &RunFilter { hide_unchanged: false, ..filter.clone() })? - shown
    } else {
        0
    };
    let per_page = q.per_page();
    let runs_pages = shown.div_ceil(per_page).max(1);
    let runs_page = q.runs_page.unwrap_or(1).clamp(1, runs_pages);
    let problems = RunFilter {
        statuses: PROBLEM_STATUSES.to_vec(),
        since: Some(now - chrono::Duration::days(7)),
        ..RunFilter::default()
    };
    let plans = plan_views(st, n);
    let maint = maint_views(n);
    let deleted = st.db.deleted_backups(&n.id)?;
    let (targets, kept_targets) = node_targets(st, n);
    let waiting = n.status.iter().flat_map(|s| &s.agent.waiting_restores);
    Ok(NodeBody {
        node: node_view(st, n),
        waiting: waiting.map(|r| (r.target.clone(), r.destination.clone(), When::at(Some(r.requested_at)))).collect(),
        jobs: st
            .db
            .jobs_page(&n.id, &filter, per_page, (runs_page - 1) * per_page)?
            .iter()
            .map(|j| job_view(&n.id, j, &deleted))
            .collect(),
        runs_page,
        runs_pages,
        runs_total,
        runs_summary: runs_summary(runs_page, runs_pages, shown, runs_total, hidden),
        runs_problems: st.db.job_count(&n.id, &problems)?,
        filter_plans: filter_plans(&st.db.job_plans(&n.id)?, &plans),
        filter: q.clone(),
        plans,
        maint_badge: maint_badge(&maint),
        maint,
        targets,
        kept_targets,
    }
    .render()?)
}

fn node_events(st: &State, n: &NodeRow, q: &EventsQuery) -> WebResult<String> {
    let runs = q.runs == "1";
    let filter = crate::db::EventFilter { before: q.before, after: q.after, runs };
    let refresh = q.after.is_some();
    let limit = if refresh { EVENTS_REFRESH_MAX } else { EVENTS_PER_PAGE + 1 };
    let mut events: Vec<EventView> = st.db.events_page(&n.id, &filter, limit)?.iter().map(event_view).collect();
    let older = (!refresh && events.len() > EVENTS_PER_PAGE).then(|| {
        events.truncate(EVENTS_PER_PAGE);
        events.last().map(|e| e.seq)
    });
    Ok(NodeEvents { events, older: older.flatten(), placeholder: !refresh && q.before.is_none(), runs }.render()?)
}

/// Badge for the collapsed maintenance section: the worst state among its tasks, if any is
/// failing, warning or running ("2 failed", "1 warning", "running").
fn maint_badge(maint: &[MaintView]) -> Option<(&'static str, String)> {
    let count = |class: &str| maint.iter().filter(|m| m.status_class == class).count();
    match (count("err"), count("warn"), count("run")) {
        (n, _, _) if n > 0 => Some(("err", format!("{n} failed"))),
        (_, n, _) if n > 0 => Some(("warn", format!("{n} {}", if n == 1 { "warning" } else { "warnings" }))),
        (_, _, n) if n > 0 => Some(("run", "running".into())),
        _ => None,
    }
}

/// "Page 2 of 4 · 36 of 912 runs · 876 unchanged hidden"
fn runs_summary(page: usize, pages: usize, shown: usize, total: usize, hidden: usize) -> String {
    let mut s = if pages > 1 { format!("Page {page} of {pages} · ") } else { String::new() };
    let runs = |n: usize| if n == 1 { "run" } else { "runs" };
    if shown == total {
        s += &format!("{total} {}", runs(total));
    } else {
        s += &format!("{shown} of {total} {}", runs(total));
    }
    if hidden > 0 {
        s += &format!(" · {hidden} unchanged hidden");
    }
    s
}

/// Options of the plan filter: the Node's plans, then the maintenance tasks and restores that
/// have runs, labelled like the runs in the table. Restores: one option per target.
fn filter_plans(with_runs: &[(String, String, String)], plans: &[PlanView]) -> Vec<(String, String)> {
    let mut backups: Vec<String> = plans.iter().map(|p| p.name.clone()).collect();
    let mut tasks = vec![];
    for (key, kind, target) in with_runs {
        let key = match kind.as_str() {
            "backup" => {
                backups.push(key.clone());
                continue;
            }
            "restore" => crate::db::restore_filter_key(target),
            _ => key.clone(),
        };
        let what = if kind == "delete" { deleted_plan(&key) } else { target };
        let label = format!("{} · {what}", kind.parse::<JobKind>().map(|k| k.label()).unwrap_or(kind));
        tasks.push((key, label));
    }
    backups.sort();
    backups.dedup();
    tasks.sort_by(|a, b| a.1.cmp(&b.1));
    tasks.dedup();
    backups.into_iter().map(|b| (b.clone(), b)).chain(tasks).collect()
}

async fn node_page(
    AxState(st): AxState<State>,
    Path(id): Path<String>,
    Query(flash): Query<Flash>,
    Query(runs): Query<RunsQuery>,
) -> WebResult {
    let n = load_node(&st, &id)?;
    let sources = st.db.sources(&id)?;
    let sources = if sources.is_empty() && !n.managed {
        n.status.as_ref().map(|s| s.config.sources.clone()).unwrap_or_default()
    } else {
        sources
    };
    html(NodeTpl {
        nav: "dashboard",
        flash,
        node: node_view(&st, &n),
        paired: n.state == NodeState::Paired,
        state: n.state.as_str(),
        managed: n.config_rev > 0,
        sources,
        max_parallel: n.max_parallel_jobs,
        static_addr: n.static_addr.clone().unwrap_or_default(),
        remotes: n.status.as_ref().map(|s| s.remotes.join(", ")).unwrap_or_default(),
        body: node_body(&st, &n, &runs)?,
        events: node_events(&st, &n, &EventsQuery::default())?,
    })
}

async fn node_partial(AxState(st): AxState<State>, Path(id): Path<String>, Query(q): Query<RunsQuery>) -> WebResult {
    let n = load_node(&st, &id)?;
    Ok(Html(node_body(&st, &n, &q)?).into_response())
}

async fn node_state_partial(AxState(st): AxState<State>, Path(id): Path<String>) -> WebResult {
    let n = load_node(&st, &id)?;
    let online = NodeOnlineTpl { online: online(&n) }.render()?;
    let state = NodeStateTpl { node: node_view(&st, &n), managed: n.config_rev > 0 }.render()?;
    Ok(Html(state + &online).into_response())
}

async fn node_events_partial(
    AxState(st): AxState<State>,
    Path(id): Path<String>,
    Query(q): Query<EventsQuery>,
) -> WebResult {
    let n = load_node(&st, &id)?;
    Ok(Html(node_events(&st, &n, &q)?).into_response())
}

#[derive(Deserialize)]
struct PairForm {
    code: String,
}

async fn node_pair(AxState(st): AxState<State>, Path(id): Path<String>, Form(f): Form<PairForm>) -> WebResult {
    let n = load_node(&st, &id)?;
    let path = format!("/nodes/{id}");
    Ok(match agents::pair(&st, &n, &f.code).await {
        Ok(name) => back(&path, Some(&format!("{name} is paired")), None),
        Err(e) => back(&path, None, Some(&format!("Pairing failed: {e:#}"))),
    })
}

#[derive(Deserialize)]
struct NodeSettingsForm {
    max_parallel_jobs: usize,
    static_addr: String,
}

async fn node_settings(
    AxState(st): AxState<State>,
    Path(id): Path<String>,
    Form(f): Form<NodeSettingsForm>,
) -> WebResult {
    let path = format!("/nodes/{id}");
    if f.max_parallel_jobs == 0 || f.max_parallel_jobs > 8 {
        return Ok(back(&path, None, Some("Parallel jobs: 1 to 8")));
    }
    let addr = f.static_addr.trim();
    st.db.set_node_settings(&id, f.max_parallel_jobs, (!addr.is_empty()).then_some(addr))?;
    st.poke.notify_one();
    Ok(back(&path, Some("Settings saved"), None))
}

async fn node_forget(AxState(st): AxState<State>, Path(id): Path<String>) -> WebResult {
    st.db.delete_node(&id)?;
    Ok(back(
        "/",
        Some("Node forgotten. If its agent is still running on the LAN, it can reappear later, e.g. after a restart."),
        None,
    ))
}

async fn node_poll(AxState(st): AxState<State>, Path(id): Path<String>) -> WebResult {
    let path = format!("/nodes/{id}");
    Ok(match agents::poll(&st, &id).await {
        Ok(()) => back(&path, Some("Status updated"), None),
        Err(e) => {
            st.db.contact_error(&id, &format!("{e:#}"))?;
            back(&path, None, Some(&format!("Poll failed: {e:#}")))
        }
    })
}

async fn plan_run(AxState(st): AxState<State>, Path((id, name)): Path<(String, String)>) -> WebResult {
    let n = load_node(&st, &id)?;
    let (class, msg) = match agents::run_plan(&st, &n, &name).await {
        Ok(m) => ("ok", m),
        Err(e) => ("err", format!("{e:#}")),
    };
    st.poke.notify_one();
    let msg = askama::filters::escape(msg, askama::filters::Html).map(|m| m.to_string()).unwrap_or_default();
    Ok(toast(class, &msg))
}

async fn job_cancel(AxState(st): AxState<State>, Path((id, job)): Path<(String, i64)>) -> WebResult {
    let n = load_node(&st, &id)?;
    let path = format!("/nodes/{id}");
    let r = agents::cancel_job(&st, &n, job).await;
    st.poke.notify_one();
    Ok(match r {
        Ok(m) => back(&path, Some(&m), None),
        Err(e) => back(&path, None, Some(&format!("Cancel failed: {e:#}"))),
    })
}

/// Answer of `/p/nodes/{id}/plans/{name}/restic-ls` for the dialog in app.js: either the
/// command (with and without the repo password) or `error`.
#[derive(serde::Serialize, Default)]
struct ResticLsJson {
    command: String,
    masked: String,
    error: String,
}

/// The `restic ls` command for a plan, with the repo password, to run on the node. A GET
/// (also works on a passive server, nothing changes) that is never cached; the session
/// cookie is SameSite=Strict, so other sites can't make the browser fetch it. Logged,
/// because it hands out a repo password.
async fn plan_restic_ls(AxState(st): AxState<State>, Path((id, name)): Path<(String, String)>) -> WebResult {
    let n = load_node(&st, &id)?;
    let answer = match plan_defs(&st, &n).into_iter().find(|p| p.name == name) {
        None => Err(format!("Unknown plan {name}")),
        Some(p) => match crate::kit::node(&st, &n.id)? {
            None => Err(format!(
                "The server has no secrets from {} yet. They arrive with the node's next status report.",
                n.display_name()
            )),
            Some(s) => crate::kit::restic_ls(&s, &p.target, &p.name),
        },
    };
    let body = match answer {
        Ok(c) => {
            tracing::info!(node = %n.display_name(), plan = %name, "restic ls command with repo password handed out");
            ResticLsJson { command: c.command, masked: c.masked, error: String::new() }
        }
        Err(error) => ResticLsJson { error, ..Default::default() },
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], axum::Json(body)).into_response())
}

// ------------------------------------------------------------------ Validation

/// Validates a node's configuration using the agent's own logic.
fn check_node_config(st: &State, n: &NodeRow, sources: Vec<Source>, plans: Vec<Plan>) -> Result<(), String> {
    let cfg = AgentConfig {
        node_id: n.id.clone(),
        node_name: n.display_name().to_string(),
        rev: 0,
        epoch: 0,
        agent: Default::default(),
        targets: st.db.targets().map_err(|e| e.to_string())?,
        sources,
        plans,
    };
    // Drop the "…:\n  - " header of the agent's error list and join the items on one line.
    validate(&cfg).map(|_| ()).map_err(|e| {
        let e = e.to_string();
        let items = e.split_once(":\n  - ").map_or(e.as_str(), |(_, rest)| rest);
        items.replace("\n  - ", "; ")
    })
}

fn reserved(name: &str) -> bool {
    // a browser resolves "." and ".." in a link
    matches!(name, "new" | "delete" | "." | "..") || name.contains(':')
}

// ------------------------------------------------------------------ Sources

#[derive(Deserialize, Default)]
struct SourceForm {
    name: String,
    paths: String,
    #[serde(default)]
    excludes: String,
    default_excludes: Option<String>,
    exclude_caches: Option<String>,
    one_file_system: Option<String>,
}

fn lines(s: &str) -> Vec<String> {
    s.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect()
}

fn source_tpl(n: &NodeRow, original: &str, err: String, s: &Source) -> SourceFormTpl {
    SourceFormTpl {
        nav: "dashboard",
        node_id: n.id.clone(),
        node_name: n.display_name().to_string(),
        original: original.to_string(),
        err,
        name: s.name.clone(),
        paths: s.paths.join("\n"),
        excludes: s.excludes.join("\n"),
        default_excludes: s.default_excludes,
        exclude_caches: s.exclude_caches,
        one_file_system: s.one_file_system,
    }
}

async fn source_new(AxState(st): AxState<State>, Path(id): Path<String>) -> WebResult {
    let n = load_node(&st, &id)?;
    let blank = Source {
        name: String::new(),
        paths: vec![],
        excludes: vec![],
        default_excludes: true,
        exclude_caches: true,
        one_file_system: false,
    };
    html(source_tpl(&n, "", String::new(), &blank))
}

async fn source_edit(AxState(st): AxState<State>, Path((id, name)): Path<(String, String)>) -> WebResult {
    let n = load_node(&st, &id)?;
    let s =
        st.db.sources(&id)?.into_iter().find(|s| s.name == name).ok_or_else(|| WebError("Unknown source".into()))?;
    html(source_tpl(&n, &name, String::new(), &s))
}

async fn source_create(st: AxState<State>, Path(id): Path<String>, f: Form<SourceForm>) -> WebResult {
    save_source(st, id, String::new(), f).await
}

async fn source_update(st: AxState<State>, Path((id, name)): Path<(String, String)>, f: Form<SourceForm>) -> WebResult {
    save_source(st, id, name, f).await
}

async fn save_source(
    AxState(st): AxState<State>,
    id: String,
    original: String,
    Form(f): Form<SourceForm>,
) -> WebResult {
    let n = load_node(&st, &id)?;
    let s = Source {
        name: f.name.trim().to_string(),
        paths: lines(&f.paths),
        excludes: lines(&f.excludes),
        default_excludes: f.default_excludes.is_some(),
        exclude_caches: f.exclude_caches.is_some(),
        one_file_system: f.one_file_system.is_some(),
    };
    let mut sources: Vec<Source> = st.db.sources(&id)?.into_iter().filter(|x| x.name != original).collect();
    let mut plans = st.db.plans(&id)?;
    if !original.is_empty() && original != s.name {
        for p in plans.iter_mut().filter(|p| p.source == original) {
            p.source = s.name.clone();
        }
    }
    let err = if reserved(&s.name) {
        Some("Name is reserved".to_string())
    } else if sources.iter().any(|x| x.name == s.name) {
        Some(format!("Source '{}' already exists", s.name))
    } else {
        sources.push(s.clone());
        check_node_config(&st, &n, sources, plans.clone()).err()
    };
    if let Some(e) = err {
        return html(source_tpl(&n, &original, e, &s));
    }
    if !original.is_empty() && original != s.name {
        st.db.delete_item(&id, "source", &original)?;
        for p in &plans {
            st.db.put_item(&id, "plan", &p.name, p)?;
        }
    }
    st.db.put_item(&id, "source", &s.name, &s)?;
    st.db.bump_rev(&id)?;
    st.poke.notify_one();
    Ok(back(&format!("/nodes/{id}"), Some(&format!("Source {} saved", s.name)), None))
}

async fn source_delete(AxState(st): AxState<State>, Path((id, name)): Path<(String, String)>) -> WebResult {
    let path = format!("/nodes/{id}");
    let users: Vec<String> = st.db.plans(&id)?.into_iter().filter(|p| p.source == name).map(|p| p.name).collect();
    if !users.is_empty() {
        return Ok(back(&path, None, Some(&format!("Source is still used by: {}", users.join(", ")))));
    }
    st.db.delete_item(&id, "source", &name)?;
    st.db.bump_rev(&id)?;
    st.poke.notify_one();
    Ok(back(&path, Some(&format!("Source {name} deleted")), None))
}

// ------------------------------------------------------------------ Plans

#[derive(Deserialize, Default, Clone)]
struct PlanForm {
    name: String,
    source: String,
    target: String,
    kind: String,
    #[serde(default)]
    cron: String,
    #[serde(default)]
    every: String,
    #[serde(default)]
    window: String,
    ac_only: Option<String>,
    #[serde(default)]
    min_battery: String,
    #[serde(default)]
    wake_delay: String,
    #[serde(default)]
    upload_kib: String,
    #[serde(default)]
    bw_window: String,
    /// Remove the bandwidth settings that the form doesn't show.
    drop_more_bandwidth: Option<String>,
    /// The user has read [`PlanFormTpl::confirm`].
    confirmed: Option<String>,
    keep_daily: u32,
    keep_weekly: u32,
    keep_monthly: u32,
    keep_yearly: u32,
    enabled: Option<String>,
    #[serde(default)]
    tags: String,
}

impl PlanForm {
    fn from_plan(p: &Plan) -> Self {
        let d =
            |x: Option<std::time::Duration>| x.map(|d| humantime::format_duration(d).to_string()).unwrap_or_default();
        let bw = p.bandwidth.first();
        PlanForm {
            name: p.name.clone(),
            source: p.source.clone(),
            target: p.target.clone(),
            kind: if p.schedule.cron.is_some() { "cron".into() } else { "every".into() },
            cron: p.schedule.cron.clone().unwrap_or_default(),
            every: d(p.schedule.every),
            window: p.schedule.window.map(|w| w.to_string()).unwrap_or_default(),
            ac_only: p.conditions.ac_only.then(|| "on".into()),
            min_battery: p.conditions.min_battery.map(|b| b.to_string()).unwrap_or_default(),
            wake_delay: d(p.conditions.wake_delay),
            upload_kib: bw.and_then(|b| b.upload_kib).map(|k| k.to_string()).unwrap_or_default(),
            bw_window: bw.and_then(|b| b.window).map(|w| w.to_string()).unwrap_or_default(),
            drop_more_bandwidth: None,
            confirmed: None,
            keep_daily: p.retention.daily,
            keep_weekly: p.retention.weekly,
            keep_monthly: p.retention.monthly,
            keep_yearly: p.retention.yearly,
            enabled: p.enabled.then(|| "on".into()),
            tags: p.tags.join(", "),
        }
    }

    /// `old`: the saved plan, for the settings that the form doesn't show.
    fn to_plan(&self, old: Option<&Plan>) -> Result<Plan, String> {
        let opt = |s: &str| Some(s.trim()).filter(|s| !s.is_empty()).map(str::to_string);
        let dur = |s: &str, what: &str| -> Result<Option<std::time::Duration>, String> {
            opt(s).map(|v| humantime::parse_duration(&v).map_err(|e| format!("{what} '{v}': {e}"))).transpose()
        };
        let window =
            |s: &str| -> Result<Option<skytender_proto::TimeWindow>, String> { opt(s).map(|v| v.parse()).transpose() };
        let schedule = if self.kind == "cron" {
            Schedule { cron: opt(&self.cron), every: None, window: None }
        } else {
            Schedule { cron: None, every: dur(&self.every, "Interval")?, window: window(&self.window)? }
        };
        let upload = opt(&self.upload_kib)
            .map(|v| v.parse::<u32>().map_err(|_| format!("Upload limit '{v}' is not a number")))
            .transpose()?;
        // the form shows the first rule without its download limit
        let mut old_rules = old
            .filter(|_| self.drop_more_bandwidth.is_none())
            .map(|p| p.bandwidth.clone())
            .unwrap_or_default()
            .into_iter();
        let old_first = old_rules.next();
        let first = BandwidthRule {
            window: window(&self.bw_window)?,
            upload_kib: upload,
            download_kib: old_first.as_ref().and_then(|r| r.download_kib),
        };
        let empty = first.window.is_none() && first.upload_kib.is_none() && first.download_kib.is_none();
        // an empty rule means "unlimited" and hides the ones after it: keep it only if it was there
        let first = Some(first).filter(|f| !empty || old_first.as_ref() == Some(f));
        let bandwidth = first.into_iter().chain(old_rules).collect();
        Ok(Plan {
            name: self.name.trim().to_string(),
            source: self.source.clone(),
            target: self.target.clone(),
            schedule,
            conditions: Conditions {
                ac_only: self.ac_only.is_some(),
                min_battery: opt(&self.min_battery)
                    .map(|v| v.parse::<u8>().map_err(|_| format!("Battery level '{v}' is not a number from 0 to 100")))
                    .transpose()?,
                wake_delay: dur(&self.wake_delay, "Wake delay")?,
            },
            bandwidth,
            retention: Retention {
                daily: self.keep_daily,
                weekly: self.keep_weekly,
                monthly: self.keep_monthly,
                yearly: self.keep_yearly,
            },
            enabled: self.enabled.is_some(),
            tags: self.tags.split(',').map(str::trim).filter(|t| !t.is_empty()).map(str::to_string).collect(),
        })
    }
}

/// The plan's bandwidth settings that the form has no fields for, in words.
fn more_bandwidth(p: &Plan) -> Vec<String> {
    let kib = |what: &str, k: Option<u32>| k.map(|k| format!("{what} limit {k} KiB/s"));
    let first = p.bandwidth.first().and_then(|r| {
        let limit = kib("download", r.download_kib)?;
        Some(r.window.map_or(limit.clone(), |w| format!("{w}: {limit}")))
    });
    let rest = p.bandwidth.iter().skip(1).map(|r| {
        let limits: Vec<String> =
            kib("upload", r.upload_kib).into_iter().chain(kib("download", r.download_kib)).collect();
        let limits = if limits.is_empty() { "unlimited".to_string() } else { limits.join(", ") };
        format!("{}: {limits}", r.window.map_or("otherwise".to_string(), |w| w.to_string()))
    });
    first.into_iter().chain(rest).collect()
}

fn plan_tpl(st: &State, n: &NodeRow, original: &str, err: String, f: PlanForm) -> WebResult<PlanFormTpl> {
    let sources = st.db.sources(&n.id)?;
    let selected_source =
        sources.iter().find(|s| s.name == f.source).or(sources.first()).map(|s| s.name.clone()).unwrap_or_default();
    let targets: Vec<(String, String)> =
        st.db.targets()?.into_iter().map(|t| (t.name.clone(), t.repository(&n.id))).collect();
    let selected_target = targets
        .iter()
        .find(|(name, _)| *name == f.target)
        .or(targets.first())
        .map(|(name, _)| name.clone())
        .unwrap_or_default();
    let more_bandwidth =
        st.db.plans(&n.id)?.iter().find(|p| p.name == original).map(more_bandwidth).unwrap_or_default();
    Ok(PlanFormTpl {
        nav: "dashboard",
        node_id: n.id.clone(),
        node_name: n.display_name().to_string(),
        original: original.to_string(),
        err,
        sources,
        selected_source,
        targets,
        selected_target,
        more_bandwidth,
        confirm: String::new(),
        takes_over: String::new(),
        f,
    })
}

/// Prefills the form for a new plan ("Create plan again" on the snapshots page).
#[derive(Deserialize, Default)]
struct PlanNewQuery {
    #[serde(default)]
    name: String,
    #[serde(default)]
    target: String,
    /// Empty: no source has the folders of the plan's backups.
    #[serde(default)]
    source: String,
}

async fn plan_new(AxState(st): AxState<State>, Path(id): Path<String>, Query(q): Query<PlanNewQuery>) -> WebResult {
    let n = load_node(&st, &id)?;
    let takes_over = if q.name.is_empty() || st.db.plans(&id)?.iter().any(|p| p.name == q.name) {
        String::new()
    } else {
        let source = if q.source.is_empty() {
            " No source on this node has exactly the folders of these backups: choose the source yourself."
        } else {
            ""
        };
        format!(
            "With this name and target, the plan takes over the backups that {} left on {}. The retention below then \
             applies to them too: the next “Clean up old snapshots” removes those it doesn't keep. With 0 in all four \
             fields nothing is removed.{source}",
            q.name, q.target
        )
    };
    let r = Retention::default();
    let f = PlanForm {
        kind: "cron".into(),
        cron: "0 1 * * *".into(),
        every: "24h".into(),
        keep_daily: r.daily,
        keep_weekly: r.weekly,
        keep_monthly: r.monthly,
        keep_yearly: r.yearly,
        enabled: Some("on".into()),
        name: q.name,
        target: q.target,
        source: q.source,
        ..Default::default()
    };
    html(PlanFormTpl { takes_over, ..plan_tpl(&st, &n, "", String::new(), f)? })
}

async fn plan_edit(AxState(st): AxState<State>, Path((id, name)): Path<(String, String)>) -> WebResult {
    let n = load_node(&st, &id)?;
    let p = st.db.plans(&id)?.into_iter().find(|p| p.name == name).ok_or_else(|| WebError("Unknown plan".into()))?;
    html(plan_tpl(&st, &n, &name, String::new(), PlanForm::from_plan(&p))?)
}

async fn plan_create(st: AxState<State>, Path(id): Path<String>, f: Form<PlanForm>) -> WebResult {
    save_plan(st, id, String::new(), f).await
}

async fn plan_update(st: AxState<State>, Path((id, name)): Path<(String, String)>, f: Form<PlanForm>) -> WebResult {
    save_plan(st, id, name, f).await
}

async fn save_plan(AxState(st): AxState<State>, id: String, original: String, Form(f): Form<PlanForm>) -> WebResult {
    let n = load_node(&st, &id)?;
    let old = st.db.plans(&id)?.into_iter().find(|p| p.name == original);
    let plan = match f.to_plan(old.as_ref()) {
        Ok(p) => p,
        Err(e) => return html(plan_tpl(&st, &n, &original, e, f)?),
    };
    let mut plans: Vec<Plan> = st.db.plans(&id)?.into_iter().filter(|x| x.name != original).collect();
    let err = if reserved(&plan.name) {
        Some("Name is reserved".to_string())
    } else if plans.iter().any(|x| x.name == plan.name) {
        Some(format!("Plan '{}' already exists", plan.name))
    } else {
        plans.push(plan.clone());
        check_node_config(&st, &n, st.db.sources(&id)?, plans).err()
    };
    if let Some(e) = err {
        return html(plan_tpl(&st, &n, &original, e, f)?);
    }
    if f.confirmed.is_none()
        && let Some(old) = old.as_ref().filter(|p| p.name != plan.name)
        && (st.db.has_plan_snapshots(&id, &old.name, &old.target)? || agent_may_have_run(&n, old))
    {
        let confirm = format!(
            "{} may have backups under this name on {}. They keep the old name: they can still be restored, but no \
             retention applies to them any more, so they stay until you delete them (see “Maintenance & Snapshots”, {}). \
             {} starts with a first backup of its own.",
            old.name, old.target, old.target, plan.name
        );
        return html(PlanFormTpl { confirm, ..plan_tpl(&st, &n, &original, String::new(), f)? });
    }
    let mut done = format!("Plan {} saved", plan.name);
    let mut kept = None;
    if let Some(old) = old.as_ref().filter(|p| p.target != plan.target)
        && may_have_backups(&st, &n, old)?
    {
        st.db.keep_target(&id, &old.target)?;
        done.push_str(&format!(". {}", kept_text(&old.target)));
        kept = Some(&old.target);
    }
    st.db.save_plan(&id, old.as_ref(), &plan)?;
    st.db.bump_rev(&id)?;
    st.poke.notify_one();
    let r = back(&format!("/nodes/{id}"), Some(&done), None);
    Ok(match kept {
        Some(t) => with_snapshots_link(r, t),
        None => r,
    })
}

/// What happens to backups whose plan was deleted or moved to another target. The message gets a
/// link to them ([`with_snapshots_link`]).
fn kept_text(target: &str) -> String {
    format!("Its backups on {target} are kept.")
}

/// The "Delete plan" dialog. It opens at once and loads what it says about the backups
/// afterwards: first the snapshots ([`plan_delete_backups`]), then the space they take up
/// ([`plan_delete_space`], the slow part).
#[derive(Template)]
#[template(path = "plan_delete.html")]
struct PlanDeleteTpl {
    node_id: String,
    plan: String,
    target: String,
}

/// The choice "also delete the backups", with everything known about them. Also the content of
/// the dialog that deletes the backups of a plan that is gone ([`leftover_delete_dialog`]).
#[derive(Template)]
#[template(path = "plan_delete_backups.html")]
struct PlanDeleteBackupsTpl {
    node_name: String,
    /// The plan no longer exists: there is nothing to choose, and `source` is empty.
    gone: bool,
    /// Where "Space freed" comes from.
    space_url: String,
    /// Why the backups can't be deleted (then nothing else is shown).
    unavailable: String,
    repository: String,
    count: usize,
    /// Local date and time of the oldest and the newest snapshot.
    oldest: String,
    newest: String,
    /// Days between them.
    span_days: i64,
    paths: Vec<String>,
    /// Size and number of files of the newest snapshot (empty if unknown).
    newest_size: String,
    newest_files: String,
    /// Snapshots of the node's other plans in the same repo (plan, number); they are kept.
    others: Vec<(String, usize)>,
    /// Snapshots of plans that are gone; can be deleted along with the plan's own.
    leftovers: Vec<Leftover>,
    /// Plans of all snapshots here that no current plan on this target stands for: the leftovers,
    /// plans that have moved to another target, and "" for snapshots without a plan. Without those
    /// that are being deleted already.
    orphans: Vec<String>,
    source: String,
    /// Plans that back up the same source to another target (`gone`: that back up these folders
    /// to any target): plan, target, last success.
    copies: Vec<(String, String, When)>,
    /// A backup of the plan is running; it is stopped first.
    running: bool,
}

/// Snapshots in a node's repo whose plan no longer exists on the node (deleted without its
/// backups, or renamed). No retention rule covers them, and they keep the data they share
/// with other snapshots in the repo.
#[derive(Debug, PartialEq)]
struct Leftover {
    plan: String,
    count: usize,
    /// Local date and time of the oldest and the newest snapshot.
    oldest: String,
    newest: String,
    /// They cover a folder that is also in the backups being deleted.
    same_paths: bool,
}

fn snapshot_day(t: DateTime<Utc>) -> String {
    t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string()
}

/// [`Leftover`]s among `snaps`, by plan name. `plans`: the names of the node's plans;
/// `paths`: the folders in the backups being deleted. Snapshots without a plan tag weren't
/// made by Skytender and are never offered.
fn leftovers(snaps: &[&SnapshotInfo], plans: &[String], paths: &[String]) -> Vec<Leftover> {
    let mut by_plan: BTreeMap<&str, Vec<&SnapshotInfo>> = BTreeMap::new();
    for &s in snaps {
        if let Some(p) = s.plan().filter(|p| !plans.iter().any(|x| x == p)) {
            by_plan.entry(p).or_default().push(s);
        }
    }
    by_plan
        .into_iter()
        .map(|(plan, v)| Leftover {
            plan: plan.to_string(),
            count: v.len(),
            oldest: v.iter().map(|s| s.time).min().map(snapshot_day).unwrap_or_default(),
            newest: v.iter().map(|s| s.time).max().map(snapshot_day).unwrap_or_default(),
            same_paths: v.iter().any(|s| s.paths.iter().any(|p| paths.contains(p))),
        })
        .collect()
}

async fn plan_delete_dialog(AxState(st): AxState<State>, Path((id, name)): Path<(String, String)>) -> WebResult {
    let n = load_node(&st, &id)?;
    let p = plan_defs(&st, &n).into_iter().find(|p| p.name == name).ok_or_else(|| WebError("Unknown plan".into()))?;
    html(PlanDeleteTpl { node_id: id, plan: name, target: p.target })
}

/// Whose backups the dialog is about.
#[derive(Clone, Copy)]
enum BackupsOf<'a> {
    Plan(&'a Plan),
    /// A plan that no longer exists.
    Gone {
        plan: &'a str,
        target: &'a str,
    },
}

/// What the dialog says about the plan's backups.
fn delete_backups_view(st: &State, n: &NodeRow, of: BackupsOf, snaps: &[SnapshotInfo]) -> PlanDeleteBackupsTpl {
    let (plan, target) = match of {
        BackupsOf::Plan(p) => (p.name.as_str(), p.target.as_str()),
        BackupsOf::Gone { plan, target } => (plan, target),
    };
    let status = n.status.as_ref();
    let (mine, rest): (Vec<_>, Vec<_>) = snaps.iter().partition(|s| s.plan() == Some(plan));
    let newest = mine.iter().max_by_key(|s| s.time);
    let oldest = mine.iter().min_by_key(|s| s.time);
    let summary = newest.and_then(|s| s.summary.as_ref());
    let mut paths: Vec<String> = mine.iter().flat_map(|s| s.paths.clone()).collect();
    paths.sort();
    paths.dedup();
    let plans: Vec<String> = plan_defs(st, n).into_iter().map(|p| p.name).collect();
    let leftovers = leftovers(&rest, &plans, &paths);
    let here: Vec<String> = plan_defs(st, n).into_iter().filter(|o| o.target == target).map(|o| o.name).collect();
    let mut orphans: Vec<String> = rest
        .iter()
        .map(|s| s.plan().unwrap_or_default().to_string())
        .filter(|o| !here.contains(o) && !being_deleted(n, o, target))
        .collect();
    orphans.sort();
    orphans.dedup();
    let mut others: BTreeMap<String, usize> = BTreeMap::new();
    for s in rest.iter().filter(|s| !leftovers.iter().any(|l| s.plan() == Some(l.plan.as_str()))) {
        *others.entry(s.plan().unwrap_or("no plan").to_string()).or_default() += 1;
    }
    let covering: Vec<String> = st
        .db
        .sources(&n.id)
        .unwrap_or_default()
        .into_iter()
        .filter(|s| paths.iter().all(|p| s.paths.contains(p)))
        .map(|s| s.name)
        .collect();
    let copies = plan_defs(st, n)
        .into_iter()
        .filter(|o| match of {
            BackupsOf::Plan(p) => o.name != p.name && o.source == p.source && o.target != p.target,
            BackupsOf::Gone { .. } => covering.contains(&o.source),
        })
        .filter_map(|o| {
            let last = status?.agent.plans.iter().find(|x| x.name == o.name)?.last_success?;
            Some((o.name, o.target, When::at(Some(last))))
        })
        .collect();
    PlanDeleteBackupsTpl {
        node_name: n.display_name().to_string(),
        gone: matches!(of, BackupsOf::Gone { .. }),
        space_url: match of {
            BackupsOf::Plan(_) => format!("/p/nodes/{}/plans/{}/delete/space", n.id, enc(plan)),
            BackupsOf::Gone { .. } => leftover_url(&n.id, target, "/space", plan),
        },
        unavailable: if mine.is_empty() { format!("There are none on {target}.") } else { String::new() },
        repository: st.db.target(target).ok().flatten().map(|t| t.repository(&n.id)).unwrap_or_default(),
        count: mine.len(),
        oldest: oldest.map(|s| snapshot_day(s.time)).unwrap_or_default(),
        newest: newest.map(|s| snapshot_day(s.time)).unwrap_or_default(),
        span_days: newest.zip(oldest).map(|(a, b)| (a.time - b.time).num_days()).unwrap_or(0),
        paths,
        newest_size: summary.map(|x| skytender_agent::fmt_bytes(x.total_bytes_processed)).unwrap_or_default(),
        newest_files: summary.map(|x| x.total_files_processed.to_string()).unwrap_or_default(),
        others: others.into_iter().collect(),
        leftovers,
        orphans,
        source: match of {
            BackupsOf::Plan(p) => p.source.clone(),
            BackupsOf::Gone { .. } => String::new(),
        },
        copies,
        running: status.is_some_and(|s| s.agent.running.iter().any(|r| r.plan == plan)),
    }
}

/// [`delete_backups_view`] of the snapshots that are on the target now.
async fn delete_backups_live(st: &State, n: &NodeRow, of: BackupsOf<'_>) -> PlanDeleteBackupsTpl {
    let target = match of {
        BackupsOf::Plan(p) => &p.target,
        BackupsOf::Gone { target, .. } => target,
    };
    let (snaps, unavailable) = if !n.status.as_ref().is_some_and(|s| s.deletes_backups) {
        (vec![], format!("The agent on {} can't do this yet – update Skytender there first.", n.display_name()))
    } else {
        match agents::snapshots(st, n, target).await {
            Ok(s) => (s, String::new()),
            Err(e) => (vec![], format!("{} couldn't list them: {e:#}", n.display_name())),
        }
    };
    let mut t = delete_backups_view(st, n, of, &snaps);
    if !unavailable.is_empty() {
        t.unavailable = unavailable;
    }
    t
}

async fn plan_delete_backups(AxState(st): AxState<State>, Path((id, name)): Path<(String, String)>) -> WebResult {
    let n = load_node(&st, &id)?;
    let p = plan_defs(&st, &n).into_iter().find(|p| p.name == name).ok_or_else(|| WebError("Unknown plan".into()))?;
    html(delete_backups_live(&st, &n, BackupsOf::Plan(&p)).await)
}

/// "Space freed" in the dialog: what restic says after a dry run.
async fn plan_delete_space(AxState(st): AxState<State>, Path((id, name)): Path<(String, String)>) -> WebResult {
    let n = load_node(&st, &id)?;
    let p = plan_defs(&st, &n).into_iter().find(|p| p.name == name).ok_or_else(|| WebError("Unknown plan".into()))?;
    Ok(space(&st, &n, &p.target, &name).await)
}

async fn space(st: &State, n: &NodeRow, target: &str, plan: &str) -> Response {
    Html(match agents::reclaimable(st, n, target, plan).await {
        Ok(r) => space_text(&r),
        Err(e) => {
            tracing::warn!(node = %n.display_name(), %plan, "working out the space to free: {e:#}");
            "couldn't be determined".into()
        }
    })
    .into_response()
}

fn space_text(r: &Reclaimable) -> String {
    use skytender_agent::fmt_bytes;
    match (r.freed, r.remaining) {
        (Some(f), Some(0)) => format!("<strong>{}</strong> – everything in the repository", fmt_bytes(f)),
        (Some(f), Some(left)) => {
            format!("<strong>{}</strong> of {}; {} stay", fmt_bytes(f), fmt_bytes(f + left), fmt_bytes(left))
        }
        (Some(f), None) => format!("<strong>{}</strong>", fmt_bytes(f)),
        (None, _) => "not reported by the restic version on the node".into(),
    }
}

#[derive(Default)]
struct PlanDeleteForm {
    /// `delete`: remove the plan's backups too (needs the password).
    backups: String,
    /// The target the dialog described.
    target: String,
    password: String,
    /// Plans that are gone and whose snapshots are to be deleted as well ([`Leftover`]).
    leftovers: Vec<String>,
    /// See [`PlanDeleteBackupsTpl::orphans`].
    orphans: Vec<String>,
}

impl PlanDeleteForm {
    fn from_fields(fields: Vec<(String, String)>) -> Self {
        let mut f = PlanDeleteForm::default();
        for (k, v) in fields {
            match k.as_str() {
                "backups" => f.backups = v,
                "target" => f.target = v,
                "password" => f.password = v,
                "orphan" => f.orphans.push(v),
                "leftover" if !f.leftovers.contains(&v) => f.leftovers.push(v),
                _ => {}
            }
        }
        f
    }
}

/// Deletes a plan and, if asked to, its backups. Answers htmx (the dialog) with an error text
/// to show there, or with a redirect to the node page once the plan is gone.
async fn plan_delete(
    AxState(st): AxState<State>,
    Path((id, name)): Path<(String, String)>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> WebResult {
    let f = PlanDeleteForm::from_fields(fields);
    let htmx = headers.contains_key("hx-request");
    let path = format!("/nodes/{id}");
    let refuse = |msg: &str| refuse(htmx, &path, msg);
    let mut kept = None;
    let done = if f.backups == "delete" {
        if !password_ok(&st, &f.password).await? {
            return Ok(refuse(WRONG_PASSWORD));
        }
        let n = load_node(&st, &id)?;
        let plans = plan_defs(&st, &n);
        let Some(p) = plans.iter().find(|p| p.name == name) else {
            return Ok(refuse("The plan no longer exists."));
        };
        if let Some(l) = f.leftovers.iter().find(|l| plans.iter().any(|p| p.name == **l)) {
            return Ok(refuse(&format!("There is a plan {l} again – nothing was deleted. Open the dialog again.")));
        }
        if p.target != f.target {
            return Ok(refuse(
                "The plan's target has changed in the meantime – nothing was deleted. Open the dialog again.",
            ));
        }
        // The agent first: it keeps the request, so the plan can go. If it can't take it, the
        // plan stays and the user can try again.
        if let Err(e) = agents::delete_backups(&st, &n, &p.target, &name).await {
            return Ok(refuse(&format!("Nothing was deleted, {} didn't accept it: {e:#}", n.display_name())));
        }
        tracing::warn!(node = %n.display_name(), plan = %name, target = %p.target, "plan deleted with all its backups");
        let (also, failed) = delete_leftovers(&st, &n, &p.target, &f.leftovers).await;
        keep_or_release(&st, &n, &p.target, &f.orphans, &also)?;
        deleted_text(&name, &p.target, &also, &failed)
    } else {
        let n = load_node(&st, &id)?;
        match plan_defs(&st, &n).into_iter().find(|p| p.name == name) {
            Some(p) if may_have_backups(&st, &n, &p)? => {
                st.db.keep_target(&id, &p.target)?;
                let text = format!("Plan {name} deleted. {}", kept_text(&p.target));
                kept = Some(p.target);
                text
            }
            _ => format!("Plan {name} deleted"),
        }
    };
    st.db.delete_plan(&id, &name)?;
    st.db.bump_rev(&id)?;
    st.poke.notify_one();
    let mut r = back(&path, Some(&done), None);
    if let Some(t) = &kept {
        r = with_snapshots_link(r, t);
    }
    Ok(if htmx { hx_redirect(r) } else { r })
}

const WRONG_PASSWORD: &str = "Wrong password – nothing was deleted.";

/// Checks the admin password; a wrong one takes a second.
async fn password_ok(st: &State, password: &str) -> WebResult<bool> {
    let ok = auth::verify_password(password, &st.db.setting("admin_hash")?.unwrap_or_default());
    if !ok {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    Ok(ok)
}

/// Why nothing was deleted: a text for the open dialog (htmx), or a message on the page `path`.
fn refuse(htmx: bool, path: &str, msg: &str) -> Response {
    if !htmx {
        return back(path, None, Some(msg));
    }
    let msg = askama::filters::escape(msg, askama::filters::Html).map(|m| m.to_string()).unwrap_or_default();
    Html(msg).into_response()
}

/// Turns a redirect into one that htmx follows with the whole page.
fn hx_redirect(mut r: Response) -> Response {
    if let Some(to) = r.headers_mut().remove(header::LOCATION) {
        r = StatusCode::OK.into_response();
        r.headers_mut().insert("HX-Redirect", to);
    }
    r
}

/// Has the node delete the backups of `plans`, which no longer exist. Returns the plans where it
/// accepted that, and those where it didn't.
async fn delete_leftovers<'a>(
    st: &State,
    n: &NodeRow,
    target: &str,
    plans: &'a [String],
) -> (Vec<&'a str>, Vec<&'a str>) {
    let (mut accepted, mut failed) = (vec![], vec![]);
    for l in plans {
        match agents::delete_backups(st, n, target, l).await {
            Ok(_) => {
                tracing::warn!(node = %n.display_name(), plan = %l, %target, "leftover backups deleted too");
                accepted.push(l.as_str());
            }
            Err(e) => {
                tracing::error!(node = %n.display_name(), plan = %l, "deleting leftover backups: {e:#}");
                failed.push(l.as_str());
            }
        }
    }
    (accepted, failed)
}

/// After a deletion: keeps the target on the node if anything is left there that no plan stands
/// for; else only a plan that uses it does. `orphans`: see [`PlanDeleteBackupsTpl::orphans`]; `deleted`:
/// those that were deleted too.
fn keep_or_release(st: &State, n: &NodeRow, target: &str, orphans: &[String], deleted: &[&str]) -> anyhow::Result<()> {
    if orphans.iter().any(|o| !deleted.contains(&o.as_str())) {
        st.db.keep_target(&n.id, target)?;
    } else {
        st.db.unkeep_target(&n.id, target)?;
    }
    Ok(())
}

// Backups of plans that no longer exist ("Backups without a plan" on the snapshots page). The
// plan's name is a parameter, not part of the path: names were less restricted in the past.

#[derive(Deserialize)]
struct LeftoverQuery {
    plan: String,
}

/// Address of the dialog that deletes a gone plan's backups, or of a part of it.
fn leftover_url(node: &str, target: &str, part: &str, plan: &str) -> String {
    format!("/p/nodes/{node}/targets/{}/leftover/delete{part}?plan={}", enc(target), enc(plan))
}

/// The dialog "Delete the backups of …". Like [`PlanDeleteTpl`], it opens at once and loads the rest.
#[derive(Template)]
#[template(path = "leftover_delete.html")]
struct LeftoverDeleteTpl {
    node_id: String,
    plan: String,
    target: String,
    backups_url: String,
}

/// Is there a plan of that name, so that these aren't leftovers?
fn plan_exists(st: &State, n: &NodeRow, plan: &str) -> bool {
    plan_defs(st, n).iter().any(|p| p.name == plan)
}

async fn leftover_delete_dialog(
    AxState(st): AxState<State>,
    Path((id, target)): Path<(String, String)>,
    Query(q): Query<LeftoverQuery>,
) -> WebResult {
    load_node(&st, &id)?;
    let backups_url = leftover_url(&id, &target, "/backups", &q.plan);
    html(LeftoverDeleteTpl { node_id: id, plan: q.plan, target, backups_url })
}

async fn leftover_delete_backups(
    AxState(st): AxState<State>,
    Path((id, target)): Path<(String, String)>,
    Query(q): Query<LeftoverQuery>,
) -> WebResult {
    let n = load_node(&st, &id)?;
    let of = BackupsOf::Gone { plan: &q.plan, target: &target };
    if plan_exists(&st, &n, &q.plan) {
        let unavailable = format!("There is a plan {} again. Delete its backups together with the plan.", q.plan);
        return html(PlanDeleteBackupsTpl { unavailable, ..delete_backups_view(&st, &n, of, &[]) });
    }
    html(delete_backups_live(&st, &n, of).await)
}

async fn leftover_delete_space(
    AxState(st): AxState<State>,
    Path((id, target)): Path<(String, String)>,
    Query(q): Query<LeftoverQuery>,
) -> WebResult {
    let n = load_node(&st, &id)?;
    Ok(space(&st, &n, &target, &q.plan).await)
}

/// Deletes the backups of a plan that no longer exists, and of others the user has ticked. Answers
/// like [`plan_delete`].
async fn leftover_delete(
    AxState(st): AxState<State>,
    Path((id, target)): Path<(String, String)>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> WebResult {
    let f = PlanDeleteForm::from_fields(fields);
    let htmx = headers.contains_key("hx-request");
    let page = format!("/nodes/{id}");
    let refuse = |msg: &str| refuse(htmx, &page, msg);
    if !password_ok(&st, &f.password).await? {
        return Ok(refuse(WRONG_PASSWORD));
    }
    let n = load_node(&st, &id)?;
    // the plan itself comes first (a hidden field), then the ticked ones
    let Some(first) = f.leftovers.first() else {
        return Ok(refuse("No plan given – nothing was deleted."));
    };
    if let Some(l) = f.leftovers.iter().find(|l| plan_exists(&st, &n, l)) {
        return Ok(refuse(&format!("There is a plan {l} again – nothing was deleted. Reload the page.")));
    }
    if let Err(e) = agents::delete_backups(&st, &n, &target, first).await {
        return Ok(refuse(&format!("Nothing was deleted, {} didn't accept it: {e:#}", n.display_name())));
    }
    tracing::warn!(node = %n.display_name(), plan = %first, %target, "all backups of a plan that is gone deleted");
    let (also, failed) = delete_leftovers(&st, &n, &target, &f.leftovers[1..]).await;
    keep_or_release(&st, &n, &target, &f.orphans, &also)?;
    st.db.bump_rev(&id)?;
    st.poke.notify_one();
    let r = back(&page, Some(&leftovers_deleted_text(first, &target, &also, &failed)), None);
    Ok(if htmx { hx_redirect(r) } else { r })
}

fn leftovers_deleted_text(plan: &str, target: &str, also: &[&str], failed: &[&str]) -> String {
    let plans = [&[plan], also].concat().join(", ");
    let mut t = format!("The backups of {plans} on {target} are being removed, see “Recent runs”.");
    if !failed.is_empty() {
        t.push_str(&format!(" The node didn't accept deleting those of {}.", failed.join(", ")));
    }
    t
}

/// The message once a plan is gone: `also`/`failed` are the plans whose leftover backups are
/// being deleted, or couldn't be.
fn deleted_text(plan: &str, target: &str, also: &[&str], failed: &[&str]) -> String {
    let also = if also.is_empty() { String::new() } else { format!(" and those left over from {}", also.join(", ")) };
    let mut t = format!("Plan {plan} deleted. Its backups on {target}{also} are being removed, see “Recent runs”.");
    if !failed.is_empty() {
        t.push_str(&format!(" The node didn't accept deleting those left over from {}.", failed.join(", ")));
    }
    t
}

// ------------------------------------------------------------------ Targets

#[derive(Deserialize, Default)]
struct TargetForm {
    name: String,
    remote: String,
    base_path: String,
    connections: u32,
    #[serde(default = "default_pack_size")]
    pack_size_mib: u32,
    #[serde(default)]
    prune: String,
    #[serde(default)]
    check: String,
    #[serde(default)]
    verify: String,
    #[serde(default)]
    verify_subset: String,
    /// The user has read [`TargetFormTpl::confirm`].
    confirmed: Option<String>,
}

impl TargetForm {
    fn from_target(t: &Target) -> Self {
        let m = &t.maintenance;
        TargetForm {
            name: t.name.clone(),
            remote: t.remote.clone(),
            base_path: t.base_path.clone(),
            connections: t.connections,
            pack_size_mib: t.pack_size_mib,
            prune: m.prune.clone().unwrap_or_default(),
            check: m.check.clone().unwrap_or_default(),
            verify: m.verify.clone().unwrap_or_default(),
            verify_subset: m.verify_subset.clone(),
            confirmed: None,
        }
    }
}

impl TargetForm {
    /// The restic repository a node gets on this target, with a placeholder for the node ID –
    /// normalized like [`save_target`] and [`Target::repository`] do. `None` until name, remote
    /// and base path are all filled in. app.js keeps it current while the user types.
    fn repo_url(&self) -> Option<String> {
        let remote = self.remote.trim().trim_end_matches(':');
        let base = self.base_path.trim();
        if self.name.trim().is_empty() || remote.is_empty() || base.is_empty() {
            return None;
        }
        let base = base.trim_end_matches('/');
        Some(format!("rclone:{remote}:{base}/<node ID>"))
    }
}

fn target_users(st: &State, name: &str) -> WebResult<Vec<String>> {
    let names: HashMap<String, String> =
        st.db.nodes()?.into_iter().map(|n| (n.id.clone(), n.display_name().to_string())).collect();
    Ok(st
        .db
        .all_plans()?
        .into_iter()
        .filter(|(_, p)| p.target == name)
        .map(|(node, p)| format!("{} ({})", p.name, names.get(&node).cloned().unwrap_or(node)))
        .collect())
}

/// Names of the nodes that keep backups on the target without a plan using it.
fn target_keepers(st: &State, name: &str) -> WebResult<Vec<String>> {
    let mut out = Vec::new();
    for id in st.db.target_keepers(name)? {
        if !st.db.plans(&id)?.iter().any(|p| p.target == name) {
            out.push(st.db.node(&id)?.map(|n| n.display_name().to_string()).unwrap_or(id));
        }
    }
    Ok(out)
}

/// Names of the nodes that may have backups on the target.
fn nodes_with_backups(st: &State, target: &str) -> WebResult<Vec<String>> {
    let kept = st.db.target_keepers(target)?;
    let mut out = Vec::new();
    for n in st.db.nodes()? {
        let mut has = kept.contains(&n.id);
        for p in st.db.plans(&n.id)?.iter().filter(|p| p.target == target) {
            has = has || may_have_backups(st, &n, p)?;
        }
        if has {
            out.push(n.display_name().to_string());
        }
    }
    Ok(out)
}

async fn targets_page(AxState(st): AxState<State>, Query(q): Query<TargetsQuery>) -> WebResult {
    let conf = crate::rclone::load(&st)?;
    let remotes = conf.as_ref().map(|(c, _)| crate::rclone::remotes(c)).unwrap_or_default();
    let all = st.db.targets()?;
    let mut targets = Vec::new();
    for t in &all {
        let n = target_users(&st, &t.name)?.len();
        let hint = if conf.is_some() && !t.remote.starts_with(':') && !remotes.iter().any(|r| r.name == t.remote) {
            "missing from rclone.conf".to_string()
        } else {
            String::new()
        };
        let m = &t.maintenance;
        let maint = [
            ("Clean up".to_string(), &m.prune),
            ("Check".to_string(), &m.check),
            (format!("Data {}", m.verify_subset), &m.verify),
        ]
        .into_iter()
        .filter_map(|(label, cron)| {
            let (text, tip) = cron_text(cron.as_deref()?);
            Some((label, text, tip))
        })
        .collect();
        targets.push((t.clone(), n, hint, maint, target_keepers(&st, &t.name)?.join(", ")));
    }
    let rclone = match conf {
        None => None,
        Some((text, at)) => {
            let tokens = crate::rclone::tokens(&st)?;
            let sha =
                crate::rclone::sha256(&crate::rclone::distributed(&text, &tokens.keys().cloned().collect::<Vec<_>>()));
            let want_tokens = crate::rclone::tokens_digest(&crate::rclone::agent_tokens(&st)?);
            let nodes = st
                .db
                .nodes()?
                .into_iter()
                .filter(|n| n.state == NodeState::Paired)
                .map(|n| {
                    let have = n.status.as_ref().and_then(|s| s.rclone_config_sha256.clone());
                    let (label, class) = if n.config_rev == 0 {
                        ("once it has a plan".to_string(), "muted")
                    } else if have.as_deref() == Some(sha.as_str()) {
                        match n.status.as_ref().map(|s| &s.rclone_tokens) {
                            _ if tokens.is_empty() => ("up to date".into(), "ok"),
                            Some(Some(t)) if *t == want_tokens => ("up to date".into(), "ok"),
                            Some(Some(_)) => ("tokens pending".into(), "warn"),
                            _ => ("agent too old – doesn't get centrally refreshed tokens (needs 0.3.0)".into(), "err"),
                        }
                    } else if !crate::rclone::agent_supports(&n.version) {
                        ("agent too old – can't apply the rclone.conf".into(), "err")
                    } else {
                        ("pending".into(), "warn")
                    };
                    (n.display_name().to_string(), label, class)
                })
                .collect();
            Some(RcloneView {
                uploaded: fmt_time(at),
                remotes: remotes
                    .iter()
                    .map(|r| {
                        let used: Vec<&str> =
                            all.iter().filter(|t| t.remote == r.name).map(|t| t.name.as_str()).collect();
                        (r.name.clone(), r.kind.clone(), used.join(", "))
                    })
                    .collect(),
                token_error: tokens
                    .values()
                    .any(|t| t.error.is_some() && crate::rclone::expiry(&t.token).is_none_or(|u| u <= Utc::now())),
                token_default: tokens
                    .iter()
                    .find(|(_, t)| t.error.is_some())
                    .or(tokens.iter().next())
                    .map(|(k, _)| k.clone())
                    .or_else(|| remotes.iter().find(|r| r.kind == "kdrive").map(|r| r.name.clone()))
                    .unwrap_or_default(),
                tokens: tokens
                    .iter()
                    .map(|(name, t)| {
                        let until = crate::rclone::expiry(&t.token);
                        let valid = until.is_some_and(|u| u > Utc::now());
                        let (label, class) = match (&t.error, valid) {
                            (Some(_), false) => ("expired – new token needed".to_string(), "err"),
                            (Some(_), true) => ("refresh failed".to_string(), "warn"),
                            (None, true) => (format!("valid until {}", fmt_time(until)), "ok"),
                            (None, false) => ("refreshing".to_string(), "warn"),
                        };
                        let detail = match &t.error {
                            Some(e) => format!("{} · {e}", fmt_time(t.error_at)),
                            None => format!("last refreshed {}", fmt_time(t.refreshed_at)),
                        };
                        let kind = remotes.iter().find(|r| &r.name == name).map(|r| r.kind.clone()).unwrap_or_default();
                        (name.clone(), kind, label, class, detail)
                    })
                    .collect(),
                text: crate::rclone::masked(&crate::rclone::merged(&text, &tokens)),
                nodes,
            })
        }
    };
    html(TargetsTpl { nav: "targets", flash: Flash { msg: q.msg, err: q.err, kept: None }, targets, rclone })
}

/// The central rclone.conf in plain text (with the current tokens) for the edit switch on
/// the Targets page, or `error`.
#[derive(serde::Serialize, Default)]
struct RcloneConfJson {
    text: String,
    error: String,
}

/// Plain-text rclone.conf for editing. Like [`plan_restic_ls`]: a GET that is never cached
/// (the SameSite=Strict session cookie keeps other sites out) and logged, because it hands
/// out the remotes' passwords and tokens.
async fn rclone_conf_plain(AxState(st): AxState<State>) -> WebResult {
    let body = match crate::rclone::full(&st)? {
        Some(text) => {
            tracing::info!("rclone.conf handed out in plain text for editing");
            RcloneConfJson { text, error: String::new() }
        }
        None => RcloneConfJson { error: "There is no central rclone.conf (any more).".into(), ..Default::default() },
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], axum::Json(body)).into_response())
}

#[derive(Deserialize)]
struct RcloneForm {
    content: String,
}

async fn rclone_save(AxState(st): AxState<State>, Form(f): Form<RcloneForm>) -> WebResult {
    let text = crate::rclone::normalize(&f.content);
    if let Err(e) = crate::rclone::validate(&text) {
        return Ok(back("/targets", None, Some(&format!("rclone.conf not saved: {e}"))));
    }
    let unchanged = crate::rclone::load(&st)?.is_some_and(|(c, _)| c == text);
    if unchanged {
        return Ok(back("/targets", Some("rclone.conf unchanged"), None));
    }
    crate::rclone::save(&st, &text).await?;
    st.db.bump_all_paired()?;
    st.poke.notify_one();
    let n = crate::rclone::remotes(&text).len();
    tracing::info!(remotes = n, "rclone.conf uploaded");
    let oauth: Vec<String> = crate::rclone::oauth_remotes(&text).into_iter().map(|(n, _)| n).collect();
    let mut msg = format!("rclone.conf with {n} remote(s) saved – distributing it to the nodes");
    if !oauth.is_empty() {
        msg.push_str(&format!(
            ". From now on only the server refreshes the tokens of {} – stop using these exact tokens on your machine (a refresh there would invalidate the server's).",
            oauth.join(", ")
        ));
    }
    let breaking = crate::rclone::stdio_breaking_options(&text);
    if !breaking.is_empty() {
        msg.push_str(&format!(
            ". Note: {} makes rclone print progress or ask questions, which breaks restic's rclone \
             connection on agents up to 1.0.1 (\"rclone stdio connection already closed\"); newer agents \
             switch it off – remove it or update those agents.",
            breaking.join(", ")
        ));
    }
    Ok(back("/targets", Some(&msg), None))
}

#[derive(Deserialize)]
struct RcloneTokenForm {
    remote: String,
    token: String,
}

/// New OAuth token for a remote (output of `rclone authorize`).
async fn rclone_token(AxState(st): AxState<State>, Form(f): Form<RcloneTokenForm>) -> WebResult {
    match crate::rclone::set_token(&st, f.remote.trim(), &f.token).await {
        Ok(first) => {
            if first {
                // Remote is centrally managed for the first time → the distributed version changes
                st.db.bump_all_paired()?;
            }
            st.poke.notify_one();
            tracing::info!(remote = %f.remote.trim(), "OAuth token set");
            Ok(back(
                "/targets",
                Some(&format!("Token for {} saved – it goes out to the nodes shortly", f.remote.trim())),
                None,
            ))
        }
        Err(e) => Ok(back("/targets", None, Some(&format!("Token not saved: {e:#}")))),
    }
}

async fn rclone_delete(AxState(st): AxState<State>) -> WebResult {
    crate::rclone::delete(&st).await?;
    st.db.bump_all_paired()?;
    st.poke.notify_one();
    tracing::info!("central rclone.conf removed");
    Ok(back("/targets", Some("Central rclone.conf removed – the nodes are back to their local one"), None))
}

async fn target_new(AxState(st): AxState<State>) -> WebResult {
    let mut f = TargetForm::from_target(&Target {
        name: String::new(),
        remote: String::new(),
        base_path: "restic".into(),
        connections: 16,
        pack_size_mib: default_pack_size(),
        password_file: None,
        maintenance: Maintenance::default(),
    });
    f.name.clear();
    target_form(&st, String::new(), String::new(), String::new(), f)
}

async fn target_edit(AxState(st): AxState<State>, Path(name): Path<String>) -> WebResult {
    let t = st.db.target(&name)?.ok_or_else(|| WebError("Unknown target".into()))?;
    target_form(&st, name, String::new(), String::new(), TargetForm::from_target(&t))
}

async fn target_create(st: AxState<State>, f: Form<TargetForm>) -> WebResult {
    save_target(st, String::new(), f).await
}

async fn target_update(st: AxState<State>, Path(name): Path<String>, f: Form<TargetForm>) -> WebResult {
    save_target(st, name, f).await
}

async fn save_target(AxState(st): AxState<State>, original: String, Form(f): Form<TargetForm>) -> WebResult {
    let opt = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    let old = st.db.target(&original)?;
    let t = Target {
        name: f.name.trim().to_string(),
        remote: f.remote.trim().trim_end_matches(':').to_string(),
        base_path: f.base_path.trim().to_string(),
        connections: f.connections,
        pack_size_mib: f.pack_size_mib,
        password_file: old.as_ref().and_then(|t| t.password_file.clone()), // not in the form
        maintenance: Maintenance {
            prune: opt(&f.prune),
            check: opt(&f.check),
            verify: opt(&f.verify),
            verify_subset: f.verify_subset.trim().to_string(),
        },
    };
    let cron_err =
        [("Clean up", &t.maintenance.prune), ("Check", &t.maintenance.check), ("Data check", &t.maintenance.verify)]
            .into_iter()
            .find_map(|(what, c)| {
                let c = c.as_ref()?;
                skytender_agent::schedule::CompiledSchedule::compile(&Schedule {
                    cron: Some(c.clone()),
                    every: None,
                    window: None,
                })
                .err()
                .map(|e| format!("{what}: {e}"))
            });
    let err = if let Some(e) = cron_err {
        Some(e)
    } else if t.maintenance.verify.is_some() && t.maintenance.verify_subset.is_empty() {
        Some("Data check subset is missing (e.g. 5%)".to_string())
    } else if t.name.is_empty() || t.name.contains(['/', ' ']) || reserved(&t.name) {
        Some("Invalid name (no spaces or '/')".to_string())
    } else if t.remote.is_empty() {
        Some("rclone remote is missing".to_string())
    } else if t.remote.trim_start_matches(':').contains(':') {
        Some(format!(
            "rclone remote: enter just the name, e.g. pcloud – without \"rclone:\" and without a path (that goes in the base path). You entered: {}",
            t.remote
        ))
    } else if t.connections == 0 || t.connections > 64 {
        Some("Connections: 1 to 64".to_string())
    } else if !PACK_SIZES_MIB.contains(&t.pack_size_mib) {
        Some(format!("Pack size: {} to {} MiB", PACK_SIZES_MIB.start(), PACK_SIZES_MIB.end()))
    } else if t.base_path.is_empty() {
        Some("Base path is missing".to_string())
    } else if t.remote == LOCAL_REMOTE && !t.base_path.starts_with('/') {
        Some(format!(
            "For local, the base path is a directory on the node and must be absolute, e.g. /srv/backup. You entered: {}",
            t.base_path
        ))
    } else if original != t.name && st.db.target(&t.name)?.is_some() {
        Some(format!("Target '{}' already exists", t.name))
    } else if !original.is_empty()
        && original != t.name
        && !(target_users(&st, &original)?.is_empty() && st.db.target_keepers(&original)?.is_empty())
    {
        Some("A target that is in use or holds backups can't be renamed".to_string())
    } else {
        None
    };
    if let Some(e) = err {
        return target_form(&st, original, e, String::new(), TargetForm::from_target(&t));
    }
    if f.confirmed.is_none()
        && let Some(old) = old.filter(|o| o.repository("") != t.repository(""))
    {
        let nodes = nodes_with_backups(&st, &old.name)?;
        if !nodes.is_empty() {
            let confirm = format!(
                "{} may have backups in {}:{}. They stay there, but Skytender only looks in the new place: it can no longer \
                 show, restore or clean them up, and the next backup starts from scratch. This is right if you have \
                 moved the repositories there yourself; otherwise create another target instead.",
                nodes.join(", "),
                old.remote,
                old.base_path
            );
            return target_form(&st, original, String::new(), confirm, TargetForm::from_target(&t));
        }
    }
    if !original.is_empty() && original != t.name {
        st.db.delete_target(&original)?;
    }
    st.db.put_target(&t)?;
    st.db.bump_revs_for_target(&t.name)?;
    st.poke.notify_one();
    Ok(back("/targets", Some(&format!("Target {} saved", t.name)), None))
}

async fn target_delete(AxState(st): AxState<State>, Path(name): Path<String>) -> WebResult {
    let users = target_users(&st, &name)?;
    if !users.is_empty() {
        return Ok(back("/targets", None, Some(&format!("Target is still used by: {}", users.join(", ")))));
    }
    // Nodes that kept backups there lose access to them; the dialog says so.
    st.db.bump_revs_for_target(&name)?;
    for node in st.db.target_keepers(&name)? {
        st.db.unkeep_target(&node, &name)?;
    }
    st.db.delete_target(&name)?;
    st.poke.notify_one();
    Ok(back("/targets", Some(&format!("Target {name} deleted")), None))
}

// ------------------------------------------------------------------ Settings

async fn settings_page(AxState(st): AxState<State>, Query(flash): Query<Flash>, headers: HeaderMap) -> WebResult {
    let names: HashMap<String, String> =
        st.db.nodes()?.into_iter().map(|n| (n.id.clone(), n.display_name().to_string())).collect();
    let recent_alerts = st
        .db
        .recent_alerts(30)?
        .into_iter()
        .map(|a| {
            (
                fmt_time(Some(a.raised_at)),
                a.cleared_at.map(|c| format!("resolved {}", fmt_time(Some(c)))).unwrap_or_else(|| "open".into()),
                a.node_id.and_then(|i| names.get(&i).cloned()).unwrap_or_default(),
                a.message,
            )
        })
        .collect();
    let role = st.role();
    let (secrets, secrets_missing) = match crate::kit::build(&st) {
        Ok(k) => (
            k.nodes
                .iter()
                .map(|n| {
                    (
                        n.secrets.node_name.clone(),
                        fmt_time(Some(n.collected_at)),
                        n.secrets.repos.iter().filter(|r| r.password.is_some()).count(),
                    )
                })
                .collect(),
            k.missing,
        ),
        Err(e) => (vec![], vec![format!("Can't read the vault: {e:#}")]),
    };
    html(SettingsTpl {
        nav: "settings",
        flash,
        mode: role.mode.label(),
        passive: role.mode != crate::role::Mode::Active,
        replica_source: role.replica_source.clone().unwrap_or_default(),
        last_replica: fmt_ago(*crate::lock(&st.last_replica)),
        active_seen: fmt_ago(*crate::lock(&st.active_seen)),
        fenced_by: role.fenced_by_epoch.map(|e| e.to_string()).unwrap_or_default(),
        secrets,
        secrets_missing,
        smtp: crate::mail::load(&st.db)?,
        unreachable_hours: st.db.setting("alert_unreachable_hours")?.unwrap_or_else(|| "168".into()),
        fallback_minutes: st.db.setting("agent_fallback_minutes")?.unwrap_or_else(|| "1440".into()),
        history_days: st
            .db
            .setting(crate::db::HISTORY_DAYS_KEY)?
            .unwrap_or_else(|| crate::db::DEFAULT_HISTORY_DAYS.to_string()),
        server_id: st.fleet().server_id.clone(),
        fleet: st.fleet().fingerprint(),
        epoch: st.db.epoch()?,
        data: st.data.display().to_string(),
        host: request_host(&headers).unwrap_or_else(|| "<this-server>".into()),
        recent_alerts,
    })
}

/// Hostname from the Host header, without the port.
fn request_host(h: &HeaderMap) -> Option<String> {
    let v = h.get(header::HOST)?.to_str().ok()?;
    let name = match v.strip_prefix('[') {
        Some(rest) => format!("[{}]", rest.split(']').next()?),
        None => v.split(':').next()?.to_string(),
    };
    (!name.is_empty()).then_some(name)
}

#[derive(Deserialize)]
struct SettingsForm {
    smtp_host: String,
    smtp_port: u16,
    smtp_security: String,
    smtp_user: String,
    smtp_password: String,
    /// Remove the saved password (an empty field keeps it).
    smtp_password_clear: Option<String>,
    smtp_from: String,
    smtp_to: String,
    unreachable_hours: u32,
    fallback_minutes: u32,
}

impl SettingsForm {
    fn smtp(&self, saved: Smtp) -> Smtp {
        let password = match self.smtp_password.as_str() {
            "" if self.smtp_password_clear.is_some() => String::new(),
            "" => saved.password,
            new => new.to_string(),
        };
        Smtp {
            host: self.smtp_host.trim().into(),
            port: self.smtp_port,
            security: self.smtp_security.clone(),
            user: self.smtp_user.trim().into(),
            password,
            from: self.smtp_from.trim().into(),
            to: self.smtp_to.trim().into(),
        }
    }
}

async fn settings_save(AxState(st): AxState<State>, Form(f): Form<SettingsForm>) -> WebResult {
    let smtp = f.smtp(crate::mail::load(&st.db)?);
    crate::mail::save(&st.db, &smtp)?;
    st.db.bump_all_paired()?; // agents get the SMTP settings for the mail fallback
    st.poke.notify_one();
    st.db.set_setting("alert_unreachable_hours", &f.unreachable_hours.max(1).to_string())?;
    st.db.set_setting("agent_fallback_minutes", &f.fallback_minutes.max(1).to_string())?;
    Ok(back("/settings", Some("Settings saved"), None))
}

#[derive(Deserialize)]
struct HistoryForm {
    history_days: u32,
}

async fn settings_history(AxState(st): AxState<State>, Form(f): Form<HistoryForm>) -> WebResult {
    st.db.set_setting(crate::db::HISTORY_DAYS_KEY, &f.history_days.to_string())?;
    let msg = match f.history_days {
        0 => "Run history is kept forever".to_string(),
        d => format!("Run history is kept for {d} days"),
    };
    Ok(back("/settings", Some(&msg), None))
}

/// Sends a test email with the settings in the form, saved or not.
async fn settings_test_mail(AxState(st): AxState<State>, headers: HeaderMap, Form(f): Form<SettingsForm>) -> WebResult {
    let smtp = f.smtp(crate::mail::load(&st.db)?);
    let sent =
        crate::mail::send(&smtp, "[Skytender] Test message", "Email delivery from the Skytender server works.").await;
    let (class, msg) = match sent {
        Ok(()) => ("ok", format!("Test email sent to {}", smtp.to)),
        Err(e) => ("err", format!("Test email failed: {e:#}")),
    };
    if headers.contains_key("hx-request") {
        let msg = askama::filters::escape(msg, askama::filters::Html).map(|m| m.to_string()).unwrap_or_default();
        return Ok(toast(class, &msg));
    }
    Ok(if class == "ok" { back("/settings", Some(&msg), None) } else { back("/settings", None, Some(&msg)) })
}

// ------------------------------------------------------------------ Maintenance, snapshots, restore

async fn maintenance_run(
    AxState(st): AxState<State>,
    Path((id, target, kind)): Path<(String, String, String)>,
) -> WebResult {
    let n = load_node(&st, &id)?;
    let (class, msg) = match agents::run_maintenance(&st, &n, &target, &kind).await {
        Ok(m) => ("ok", m),
        Err(e) => ("err", format!("{e:#}")),
    };
    st.poke.notify_one();
    let msg = askama::filters::escape(msg, askama::filters::Html).map(|m| m.to_string()).unwrap_or_default();
    Ok(toast(class, &msg))
}

struct SnapView {
    id: String,
    short_id: String,
    time: When,
    plan: String,
    /// No current plan here stands for it (see [`OrphanView`]).
    orphan: bool,
    paths: Vec<String>,
    size: String,
    files: String,
}

/// Snapshots on a target that no retention covers any more: their plan is gone, or backs up to
/// another target now.
#[derive(Debug, PartialEq)]
struct OrphanView {
    plan: String,
    count: usize,
    /// Local date and time of the oldest and the newest snapshot.
    oldest: String,
    newest: String,
    paths: Vec<String>,
    /// Where the plan backs up to now (empty: it's gone). Its old backups can't be deleted or
    /// taken over: for the agent they belong to the plan.
    moved_to: String,
    delete_url: String,
    /// The form for a new plan that takes the backups over.
    create_url: String,
    /// They are being deleted right now.
    deleting: bool,
}

/// [`OrphanView`]s among the snapshots on `target`, by plan name. Snapshots without a plan tag
/// weren't made by Skytender and don't count.
fn orphan_views(st: &State, n: &NodeRow, target: &str, snaps: &[SnapshotInfo]) -> Vec<OrphanView> {
    let plans = plan_defs(st, n);
    let sources = st.db.sources(&n.id).unwrap_or_default();
    let mut by_plan: BTreeMap<&str, Vec<&SnapshotInfo>> = BTreeMap::new();
    for s in snaps {
        if let Some(p) = s.plan().filter(|p| !plans.iter().any(|x| x.name == *p && x.target == target)) {
            by_plan.entry(p).or_default().push(s);
        }
    }
    let sorted = |v: &[String]| {
        let mut v = v.to_vec();
        v.sort();
        v
    };
    by_plan
        .into_iter()
        .map(|(plan, v)| {
            let newest = v.iter().max_by_key(|s| s.time);
            let folders = newest.map(|s| sorted(&s.paths)).unwrap_or_default();
            let source = sources.iter().find(|s| sorted(&s.paths) == folders);
            let mut paths: Vec<String> = v.iter().flat_map(|s| s.paths.clone()).collect();
            paths.sort();
            paths.dedup();
            let mut create_url = format!("/nodes/{}/plans/new?name={}&target={}", n.id, enc(plan), enc(target));
            if let Some(s) = source {
                create_url.push_str(&format!("&source={}", enc(&s.name)));
            }
            OrphanView {
                plan: plan.to_string(),
                count: v.len(),
                oldest: v.iter().map(|s| s.time).min().map(snapshot_day).unwrap_or_default(),
                newest: newest.map(|s| snapshot_day(s.time)).unwrap_or_default(),
                paths,
                moved_to: plans.iter().find(|p| p.name == plan).map(|p| p.target.clone()).unwrap_or_default(),
                delete_url: leftover_url(&n.id, target, "", plan),
                create_url,
                deleting: being_deleted(n, plan, target),
            }
        })
        .collect()
}

#[derive(Template)]
#[template(path = "snapshots.html")]
struct SnapshotsTpl {
    nav: &'static str,
    node_id: String,
    node_name: String,
    target: String,
    err: String,
    orphans: Vec<OrphanView>,
    snaps: Vec<SnapView>,
}

async fn snapshots_page(AxState(st): AxState<State>, Path((id, target)): Path<(String, String)>) -> WebResult {
    let n = load_node(&st, &id)?;
    let (snaps, err) = match agents::snapshots(&st, &n, &target).await {
        Ok(s) => (s, String::new()),
        Err(e) => (vec![], format!("Couldn't fetch snapshots: {e:#}")),
    };
    let orphans = orphan_views(&st, &n, &target, &snaps);
    let snaps = snaps
        .into_iter()
        .map(|s| SnapView {
            orphan: orphans.iter().any(|o| s.plan() == Some(&o.plan)),
            plan: s.plan().unwrap_or("–").to_string(),
            time: When::at(Some(s.time)),
            size: s
                .summary
                .as_ref()
                .map(|x| skytender_agent::fmt_bytes(x.total_bytes_processed))
                .unwrap_or_else(|| "–".into()),
            files: s.summary.as_ref().map(|x| x.total_files_processed.to_string()).unwrap_or_else(|| "–".into()),
            id: s.id,
            short_id: s.short_id,
            paths: s.paths,
        })
        .collect();
    html(SnapshotsTpl {
        nav: "dashboard",
        node_id: id,
        node_name: n.display_name().to_string(),
        target,
        err,
        orphans,
        snaps,
    })
}

struct EntryView {
    name: String,
    path: String,
    is_dir: bool,
    size: String,
    mtime: String,
}

#[derive(Template)]
#[template(path = "browse.html")]
struct BrowseTpl {
    nav: &'static str,
    node_id: String,
    node_name: String,
    target: String,
    snap: String,
    path: String,
    parent: String,
    crumbs: Vec<(String, String)>,
    entries: Vec<EntryView>,
    err: String,
    /// The snapshot no longer exists.
    gone: bool,
    restore_dir: String,
    modes: Vec<(&'static str, &'static str)>,
    flash: Flash,
}

#[derive(Deserialize)]
struct BrowseQuery {
    path: Option<String>,
}

fn parent_of(path: &str) -> String {
    let p = path.trim_end_matches('/');
    match p.rfind('/') {
        Some(0) | None => "/".into(),
        Some(i) => p[..i].to_string(),
    }
}

/// Does this error from the agent mean that the snapshot no longer exists? The second text is
/// what agents up to 1.2.0 report.
fn snapshot_gone(err: &str) -> bool {
    err.contains("no matching ID found") || err.contains("failed to load snapshot") && err.contains("does not exist")
}

async fn browse_page(
    AxState(st): AxState<State>,
    Path((id, target, snap)): Path<(String, String, String)>,
    Query(q): Query<BrowseQuery>,
    Query(flash): Query<Flash>,
) -> WebResult {
    let n = load_node(&st, &id)?;
    let path = q.path.filter(|p| p.starts_with('/')).unwrap_or_else(|| "/".into());
    let (entries, err) = match agents::ls(&st, &n, &target, &snap, &path).await {
        Ok(e) => (e, String::new()),
        Err(e) => (vec![], format!("Couldn't read directory: {e:#}")),
    };
    let gone = snapshot_gone(&err);
    let mut crumbs = vec![("/".to_string(), "/".to_string())];
    let mut acc = String::new();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        acc.push('/');
        acc.push_str(part);
        crumbs.push((acc.clone(), part.to_string()));
    }
    let entries = entries
        .into_iter()
        .map(|e| EntryView {
            is_dir: e.kind == "dir",
            size: if e.kind == "dir" {
                String::new()
            } else {
                e.size.map(skytender_agent::fmt_bytes).unwrap_or_default()
            },
            mtime: e.mtime.map(|t| t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default(),
            name: e.name,
            path: e.path,
        })
        .collect();
    // The agent creates <date>-<snapshot> below it (agent.restore_dir, default /var/tmp/skytender-restore)
    let restore_dir = "agent.restore_dir, default /var/tmp/skytender-restore".to_string();
    html(BrowseTpl {
        nav: "dashboard",
        node_id: id,
        node_name: n.display_name().to_string(),
        target,
        snap,
        parent: parent_of(&path),
        path,
        crumbs,
        entries,
        err,
        gone,
        restore_dir,
        modes: OVERWRITE_MODES
            .iter()
            .map(|m| {
                (
                    *m,
                    match *m {
                        "never" => "never overwrite (recommended)",
                        "if-newer" => "overwrite if the snapshot is newer",
                        "if-changed" => "overwrite if changed",
                        _ => "always overwrite",
                    },
                )
            })
            .collect(),
        flash,
    })
}

/// The destination of a restore from the browse form: `None` = a new folder in the agent's
/// restore directory. A path typed into the field counts even when the "custom" radio isn't
/// selected: the form's script ties the two together and clears the field when "default" is
/// picked, so a non-empty field without "custom" means the script didn't run (or the browser
/// restored the field) – dropping the path would silently restore somewhere else.
fn restore_destination(mode: &str, dest: &str) -> Result<Option<String>, &'static str> {
    let dest = dest.trim();
    if mode != "custom" && dest.is_empty() {
        return Ok(None);
    }
    if !dest.starts_with('/') {
        return Err("Custom destination path must be absolute");
    }
    Ok(Some(dest.to_string()))
}

async fn restore_submit(
    AxState(st): AxState<State>,
    Path((id, target, snap)): Path<(String, String, String)>,
    Form(fields): Form<Vec<(String, String)>>,
) -> WebResult {
    let n = load_node(&st, &id)?;
    let get = |k: &str| fields.iter().find(|(a, _)| a == k).map(|(_, v)| v.trim().to_string()).unwrap_or_default();
    let include: Vec<String> = fields.iter().filter(|(k, _)| k == "sel").map(|(_, v)| v.clone()).collect();
    let back_to = format!("/nodes/{id}/targets/{}/snapshots/{snap}?path={}", enc(&target), enc(&get("path")));
    if include.is_empty() {
        return Ok(back(&back_to, None, Some("Nothing selected")));
    }
    let destination = match restore_destination(&get("dest_mode"), &get("dest")) {
        Ok(d) => d,
        Err(msg) => return Ok(back(&back_to, None, Some(msg))),
    };
    let req = RestoreRequest { target, snapshot: snap, include, destination, overwrite: get("overwrite") };
    let path = format!("/nodes/{id}");
    Ok(match agents::restore(&st, &n, &req).await {
        Ok(m) => {
            st.poke.notify_one();
            back(&path, Some(&m), None)
        }
        Err(e) => back(&path, None, Some(&format!("Restore not started: {e:#}"))),
    })
}

// ------------------------------------------------------------------ Role, bundle, emergency kit

async fn banner(AxState(st): AxState<State>) -> Response {
    let role = st.role();
    let html_text = match role.mode {
        crate::role::Mode::Active => String::new(),
        crate::role::Mode::Standby => format!(
            r#"<div class="banner standby">Standby – replicating from <code>{}</code>, read-only. If the active server fails: <a href="/settings">Settings → Promote</a>.</div>"#,
            askama::filters::escape(role.replica_source.unwrap_or_default(), askama::filters::Html)
                .map(|m| m.to_string())
                .unwrap_or_default()
        ),
        crate::role::Mode::Fenced => format!(
            r#"<div class="banner fenced">Fenced – another server is active (epoch {}). This server no longer makes any changes. <a href="/settings">Details</a></div>"#,
            role.fenced_by_epoch.unwrap_or_default()
        ),
    };
    Html(html_text).into_response()
}

async fn settings_promote(AxState(st): AxState<State>) -> WebResult {
    Ok(match crate::replica::promote(&st).await {
        Ok(epoch) => back(
            "/settings",
            Some(&format!("This server is now active (epoch {epoch}). The agents will follow on their next poll.")),
            None,
        ),
        Err(e) => back("/settings", None, Some(&format!("Promotion failed: {e:#}"))),
    })
}

#[derive(Deserialize)]
struct SecretForm {
    passphrase: String,
    passphrase2: String,
    include_db: Option<String>,
}

fn download(name: &str, bytes: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        bytes,
    )
        .into_response()
}

async fn settings_bundle(AxState(st): AxState<State>, Form(f): Form<SecretForm>) -> WebResult {
    if f.passphrase != f.passphrase2 {
        return Ok(back("/settings", None, Some("Passphrases don't match")));
    }
    let fleet = st.fleet();
    Ok(match crate::bundle::export(&st.data, &st.db, &fleet, &f.passphrase, f.include_db.as_deref() == Some("1")) {
        Ok(b) => {
            tracing::warn!("fleet bundle exported via the web UI");
            download(&format!("skytender-fleet-{}-{}.stbundle", fleet.fingerprint(), Local::now().format("%Y%m%d")), b)
        }
        Err(e) => back("/settings", None, Some(&format!("Export failed: {e:#}"))),
    })
}

async fn settings_kit(AxState(st): AxState<State>, Form(f): Form<SecretForm>) -> WebResult {
    if f.passphrase != f.passphrase2 {
        return Ok(back("/settings", None, Some("Passphrases don't match")));
    }
    Ok(match crate::kit::export(&st, &f.passphrase) {
        Ok(b) => {
            tracing::warn!("emergency kit exported via the web UI");
            download(&format!("skytender-emergency-kit-{}.stkit", Local::now().format("%Y%m%d")), b)
        }
        Err(e) => back("/settings", None, Some(&format!("Emergency kit failed: {e:#}"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_jobs_show_speed_and_steps() {
        use skytender_proto::status::{Progress, RunningJob, Transfer, Trigger};
        let job = |kind, progress| RunningJob {
            job_id: 1,
            kind,
            plan: "home".into(),
            target: "pcloud".into(),
            trigger: Trigger::Manual,
            initial: false,
            started_at: Utc::now(),
            progress,
            cancelling: false,
        };
        let backup = Progress {
            percent_done: 0.64,
            bytes_done: 64 << 20,
            total_bytes: 100 << 20,
            seconds_elapsed: 240,
            ..Default::default()
        };
        let v = run_view(&job(JobKind::Backup, Some(backup.clone())));
        assert_eq!(v.detail, "64.0 MiB / 100.0 MiB · running for 4 min", "agents that report no speed yet");
        let transfer = Some(Transfer { bytes: 1, current_mbit_s: 92.3, average_mbit_s: 8.51 });
        let v = run_view(&job(JobKind::Backup, Some(Progress { transfer, ..backup })));
        assert_eq!((v.percent.as_deref(), v.percent_of), (Some("64"), " read"));
        assert_eq!(v.detail, "64.0 MiB / 100.0 MiB · running for 4 min");
        assert_eq!(v.speed.as_deref(), Some("92 Mbit/s (avg 8.5 Mbit/s)"));

        let step = |files_done, total_files, percent_done| Progress {
            percent_done,
            files_done,
            total_files,
            seconds_elapsed: 5,
            step: Some("deleting data files".into()),
            ..Default::default()
        };
        let v = run_view(&job(JobKind::Delete, Some(step(4, 16, 0.25))));
        assert_eq!((v.percent.as_deref(), v.percent_of), (Some("25"), ""));
        assert_eq!(v.detail, "deleting data files · 4 / 16 · running for 5 s");
        let v = run_view(&job(JobKind::Delete, Some(step(0, 0, 0.0))));
        assert_eq!((v.percent, v.detail.as_str()), (None, "deleting data files … · running for 5 s"));
        assert_eq!(run_view(&job(JobKind::Delete, None)).percent, None);

        // cancelled: restic stops, then the uploaded data is removed
        let cancelled = |kind, progress| run_view(&RunningJob { cancelling: true, ..job(kind, progress) });
        let v = cancelled(JobKind::Backup, Some(Progress { percent_done: 0.64, ..Default::default() }));
        assert_eq!((v.percent, v.detail.as_str()), (None, "cancelling – stopping the upload …"));
        let v = cancelled(JobKind::Backup, Some(step(4, 16, 0.25)));
        assert_eq!((v.percent.as_deref(), v.percent_of), (Some("25"), ""));
        assert_eq!(v.detail, "cancelling – deleting data files · 4 / 16 · running for 5 s");
        let v = cancelled(JobKind::Backup, None);
        assert!(v.percent.is_none() && v.detail.contains("removing the data uploaded so far"));
        let v = cancelled(JobKind::Delete, Some(step(4, 16, 0.25)));
        assert_eq!((v.percent, v.detail.as_str()), (None, "cancelling …"));
    }

    #[test]
    fn restore_destination_honours_a_typed_path() {
        assert_eq!(restore_destination("default", ""), Ok(None));
        assert_eq!(restore_destination("default", "  "), Ok(None));
        assert_eq!(restore_destination("custom", "/home/me/restore"), Ok(Some("/home/me/restore".into())));
        assert_eq!(restore_destination("custom", " / "), Ok(Some("/".into())));
        // Typed, but the radio was left on "default": the path still wins.
        assert_eq!(restore_destination("default", "/Users/me/tmp/restore"), Ok(Some("/Users/me/tmp/restore".into())));
        assert_eq!(restore_destination("", "/srv/r"), Ok(Some("/srv/r".into())));
        assert!(restore_destination("custom", "").is_err());
        assert!(restore_destination("custom", "relative/path").is_err());
        assert!(restore_destination("default", "relative/path").is_err());
    }

    #[test]
    fn upload_plot_preserves_timing_and_handles_idle_transfers() {
        assert!(rate_chart(&[]).is_none());
        assert!(rate_chart(&[(1, 23.0)]).is_none());
        let chart = rate_chart(&[(0, 0.0), (15, 0.0), (60, 0.0)]).unwrap();
        assert_eq!(chart.points, "0.0,80.0 150.0,80.0 600.0,80.0");
        assert_eq!(chart.span, "1 min");
    }

    #[test]
    fn dashboard_shows_each_nodes_agent_version() {
        let node = |name: &str, version: &str| NodeView {
            id: name.into(),
            name: name.into(),
            os: "linux".into(),
            version: version.into(),
            icon: "server",
            addr: String::new(),
            online: true,
            last_contact: When::default(),
            error: String::new(),
            sync: String::new(),
            sync_class: "ok",
            plans_ok: 0,
            plans_bad: 0,
            plans_overdue: 0,
            plans: vec![],
            running: vec![],
            history: vec![],
        };
        let html = DashboardBody {
            kpis: Kpis::default(),
            alerts: vec![],
            paired: vec![node("a", "1.4.0"), node("b", "1.3.0"), node("c", "")],
            pending: vec![],
            foreign: vec![],
        }
        .render()
        .unwrap();
        let row = |name: &str| {
            let from = html.find(&format!(r#"href="/nodes/{name}""#)).unwrap();
            html[from..].split("</tr>").next().unwrap().to_string()
        };
        assert!(row("a").contains(r#"<div class="sub">Agent 1.4.0</div>"#), "{html}");
        assert!(row("b").contains(r#"<div class="sub">Agent 1.3.0</div>"#), "{html}");
        assert!(!row("c").contains("Agent"), "{html}");
    }

    fn node(id: &str) -> SimpleNode {
        SimpleNode {
            id: id.into(),
            name: id.into(),
            os: "macos".into(),
            icon: "laptop",
            addr: "192.0.2.2".into(),
            seen: When::default(),
            fleet: "00f382f1aba50257".into(),
        }
    }

    #[test]
    fn target_form_previews_repo_url_once_filled_in() {
        let form = |name: &str, remote: &str, base: &str| TargetForm {
            name: name.into(),
            remote: remote.into(),
            base_path: base.into(),
            connections: 16,
            ..Default::default()
        };
        let render = |f| {
            TargetFormTpl {
                nav: "targets",
                original: String::new(),
                err: String::new(),
                password_file: String::new(),
                confirm: String::new(),
                f,
                remotes: vec![],
            }
            .render()
            .unwrap()
        };

        let f = form("internxt", " internxt: ", "backups/");
        assert_eq!(f.repo_url().as_deref(), Some("rclone:internxt:backups/<node ID>"));
        let html = render(f);
        assert!(html.contains("<code>rclone:internxt:backups/&#60;node ID&#62;</code>"), "{html}");
        assert!(!html.contains(r#"data-repo-url aria-live="polite" hidden"#));

        for f in [form("", "internxt", "backups"), form("x", "", "backups"), form("x", "internxt", " ")] {
            assert_eq!(f.repo_url(), None);
            assert!(render(f).contains(r#"data-repo-url aria-live="polite" hidden"#));
        }
    }

    #[test]
    fn remote_dropdown_lists_local_first_then_rclone_conf() {
        let conf = crate::rclone::remotes("[pcloud]\ntype = pcloud\n[box]\ntype = sftp\n");
        let opts = |current: &str| {
            remote_options(&conf, current)
                .into_iter()
                .map(|o| format!("{}={}{}", o.value, o.label, if o.selected { " *" } else { "" }))
                .collect::<Vec<_>>()
        };
        assert_eq!(opts(""), [":local=local (directory on the node)", "pcloud=pcloud (pcloud)", "box=box (sftp)"]);
        assert_eq!(opts(":local")[0], ":local=local (directory on the node) *");
        assert_eq!(opts("box")[2], "box=box (sftp) *");
        // A remote that isn't in rclone.conf (any more) stays selected instead of silently changing.
        assert_eq!(opts("gone").last().unwrap(), "gone=gone (not in rclone.conf) *");
        assert_eq!(opts("gone").len(), 4);
    }

    #[test]
    fn target_form_has_the_pack_size() {
        // a form page from before the update has no such field
        let f: TargetForm =
            serde_json::from_str(r#"{"name":"a","remote":"a","base_path":"r","connections":16}"#).unwrap();
        assert_eq!(f.pack_size_mib, 16);
        let f = TargetForm { pack_size_mib: 64, ..f };
        let html = TargetFormTpl {
            nav: "targets",
            original: "a".into(),
            err: String::new(),
            password_file: String::new(),
            confirm: String::new(),
            f,
            remotes: vec![],
        }
        .render()
        .unwrap();
        assert!(html.contains(r#"name="pack_size_mib" min="4" max="128" value="64""#), "{html}");
    }

    #[test]
    fn local_target_previews_its_directory() {
        let f = TargetForm {
            name: "usb".into(),
            remote: ":local".into(),
            base_path: "/".into(),
            connections: 4,
            ..Default::default()
        };
        assert_eq!(f.repo_url().as_deref(), Some("rclone::local:/<node ID>"));
        let t = Target {
            name: "usb".into(),
            remote: ":local".into(),
            base_path: "/".into(),
            connections: 4,
            pack_size_mib: 16,
            password_file: None,
            maintenance: Maintenance::default(),
        };
        assert_eq!(t.repository("<node ID>"), "rclone::local:/<node ID>");
        let html = TargetFormTpl {
            nav: "targets",
            original: "usb".into(),
            err: String::new(),
            password_file: String::new(),
            confirm: String::new(),
            remotes: remote_options(&[], &f.remote),
            f,
        }
        .render()
        .unwrap();
        assert!(html.contains(r#"<option value=":local" selected>"#), "{html}");
        assert!(html.contains(r#"placeholder="/srv/backup""#));
        assert!(html.contains("upload an rclone.conf"));
    }

    #[test]
    fn rclone_conf_is_one_field_masked_until_edit() {
        let tpl = |rclone| TargetsTpl { nav: "targets", flash: Flash::default(), targets: vec![], rclone };
        // No central config: the field is editable right away, with file upload and no switch.
        let html = tpl(None).render().unwrap();
        assert_eq!(html.matches(r#"<textarea name="content""#).count(), 1, "{html}");
        assert!(!html.contains("data-conf-edit") && !html.contains(" readonly"), "{html}");
        assert!(html.contains(r#"<div class="conf-actions">"#) && html.contains("Upload and distribute"), "{html}");

        // Central config: one read-only field with the masked text, the switch loads the plain text.
        let conf = "[pcloud]\ntype = pcloud\ntoken = {\"access_token\":\"secret\"}\n";
        let view = RcloneView {
            uploaded: String::new(),
            remotes: vec![],
            tokens: vec![],
            token_error: false,
            token_default: String::new(),
            text: crate::rclone::masked(conf),
            nodes: vec![],
        };
        let html = tpl(Some(view)).render().unwrap();
        assert_eq!(html.matches(r#"<textarea name="content""#).count(), 1, "{html}");
        assert!(html.contains(r#"data-rclone-conf="/p/rclone-conf""#), "{html}");
        assert!(html.contains(r#"role="switch" data-conf-edit"#) && html.contains(" readonly "), "{html}");
        assert!(html.contains("token = ••••••••") && !html.contains("secret"), "{html}");
        assert!(
            html.contains(r#"<div class="conf-actions" hidden>"#) && html.contains("Save and distribute"),
            "{html}"
        );
    }

    #[test]
    fn pending_and_foreign_nodes_can_be_forgotten() {
        let html = DashboardBody {
            kpis: Kpis::default(),
            alerts: vec![],
            paired: vec![],
            pending: vec![node("p1")],
            foreign: vec![node("f1")],
        }
        .render()
        .unwrap();
        assert!(html.contains(r#"action="/nodes/p1/forget""#));
        assert!(html.contains(r#"action="/nodes/f1/forget""#));
        assert_eq!(html.matches(">Forget</button>").count(), 2);
    }

    fn job(id: i64, status: JobStatus) -> JobRecord {
        serde_json::from_value(serde_json::json!({
            "id": id, "plan": "home", "target": "pcloud", "trigger": "schedule", "initial": false,
            "started_at": "2026-11-30T10:00:00Z", "finished_at": null, "status": status.as_str(),
            "exit_code": null, "snapshot_id": null, "files_new": null, "files_changed": null,
            "data_added": null, "data_added_packed": null, "bytes_processed": null,
            "duration_secs": null, "retries": 0, "file_errors": 0, "error": null
        }))
        .unwrap()
    }

    #[test]
    fn deleted_snapshots_have_no_link() {
        let mut j = job(1, JobStatus::Success);
        j.snapshot_id = Some("9f3c2a71aabb".into());
        let hour = chrono::Duration::hours(1);
        let deleted = |target: &str, until| HashMap::from([(("home".to_string(), target.to_string()), until)]);
        let v = job_view("n", &j, &deleted("pcloud", j.started_at + hour));
        assert!(v.snapshot_deleted && v.snapshot_href.is_empty());
        assert_eq!(v.snapshot, "9f3c2a71", "the ID stays visible");
        for keep in [HashMap::new(), deleted("kdrive", j.started_at + hour), deleted("pcloud", j.started_at - hour)] {
            let v = job_view("n", &j, &keep);
            assert!(!v.snapshot_deleted && v.snapshot_href.contains("/snapshots/9f3c2a71aabb"));
        }
        j.snapshot_id = None;
        assert!(!job_view("n", &j, &deleted("pcloud", j.started_at + hour)).snapshot_deleted, "nothing to delete");
    }

    #[test]
    fn missing_snapshots_are_explained() {
        assert!(snapshot_gone(r#"HTTP 502: restic --no-lock: no matching ID found for prefix "bc3800731b""#));
        assert!(snapshot_gone("failed to load snapshot bc380073: <snapshot/bc3800731b> does not exist"));
        assert!(!snapshot_gone("HTTP 502: repository does not exist") && !snapshot_gone(""));
        let page = |err: &str| {
            BrowseTpl {
                nav: "dashboard",
                node_id: "n".into(),
                node_name: "mac".into(),
                target: "pcloud".into(),
                snap: "9f3c2a71aabb".into(),
                path: "/".into(),
                parent: "/".into(),
                crumbs: vec![],
                entries: vec![],
                err: err.into(),
                gone: snapshot_gone(err),
                restore_dir: String::new(),
                modes: vec![],
                flash: Flash::default(),
            }
            .render()
            .unwrap()
        };
        let html = page("HTTP 502: no matching ID found");
        assert!(html.contains("no longer exists") && html.contains(r#"href="/nodes/n/targets/pcloud/snapshots""#));
        assert!(!html.contains("502") && !html.contains("Restore selected"), "{html}");
        let html = page("HTTP 502: timeout");
        assert!(html.contains("timeout") && html.contains("Restore selected"));
    }

    #[test]
    fn history_strip_is_padded_and_oldest_first() {
        // Newest first, as from the DB: the failed run is the most recent one.
        let jobs = vec![job(3, JobStatus::Failed), job(2, JobStatus::Success), job(1, JobStatus::Warning)];
        let cells = history_from(&jobs, 1);
        assert_eq!(cells.len(), HISTORY_LEN);
        let classes: Vec<&str> = cells.iter().map(|c| c.class).collect();
        assert!(classes[..HISTORY_LEN - 4].iter().all(|c| *c == "none"));
        assert_eq!(&classes[HISTORY_LEN - 4..], &["warn", "ok", "err", "run"]);
    }

    #[test]
    fn relative_times() {
        let now = Utc::now();
        let s = |secs: i64| chrono::Duration::seconds(secs);
        assert_eq!(fmt_rel(now - s(3), now, false), "just now");
        assert_eq!(fmt_rel(now - s(12), now, false), "12 s ago");
        assert_eq!(fmt_rel(now - s(7200), now, false), "2 h ago");
        assert_eq!(fmt_rel(now - s(100_000), now, false), "1 day ago");
        assert_eq!(fmt_rel(now + s(600), now, true), "in 10 min");
        assert_eq!(fmt_rel(now - s(600), now, true), "due now");
        assert_eq!(When::at(None).to_string(), "–");
        assert!(When::at(Some(now)).to_string().starts_with("<time datetime="));
    }

    #[test]
    fn cron_hints() {
        let h = cron_hint(" 0 5 * * 0 ", "Off");
        assert_eq!((h.class, h.text.as_str()), ("ok", "Sundays at 05:00"));
        let h = cron_hint("", "Off");
        assert_eq!((h.class, h.text.as_str()), ("", "Off"));
        let h = cron_hint("0 5 * *", "");
        assert_eq!(h.class, "err");
        assert_eq!(h.text, "Invalid: Pattern must have between 5 and 7 fields");
        assert_eq!(cron_hint("61 * * * *", "").class, "err");
        // Valid, but a shape the describer doesn't cover.
        let h = cron_hint("0 5 1-7 * 1", "");
        assert_eq!(h.class, "ok");
    }
}

/// Requests against the real router and database: what the UI promises has to hold.
#[cfg(test)]
mod flow_tests;

/// Sample-data pages for the README screenshots (`docs/screenshots/render.sh`).
#[cfg(test)]
mod runs_tests {
    use super::*;

    fn query(s: &str) -> RunsQuery {
        let uri: axum::http::Uri = format!("/p/nodes/n?{s}").parse().unwrap();
        Query::<RunsQuery>::try_from_uri(&uri).unwrap().0
    }

    #[test]
    fn runs_query_to_filter() {
        let now = Utc::now();
        let f = query("").filter(now);
        assert_eq!(f, crate::db::RunFilter::default(), "default: all runs, unchanged ones too");
        let hide = crate::db::RunFilter { hide_unchanged: true, ..Default::default() };
        assert_eq!(query("unchanged=0").filter(now), hide, "Show unchanged unticked");
        assert_eq!(query("unchanged=1").filter(now), crate::db::RunFilter::default(), "old links still show them");
        let f = query("status=problems&plan=home&trigger=catch_up&period=7d&q=+%23912+&unchanged=0&per_page=50")
            .filter(now);
        assert_eq!(f.statuses, PROBLEM_STATUSES.to_vec());
        assert_eq!(f.plan.as_deref(), Some("home"));
        assert_eq!(f.trigger, Some("catch_up"));
        assert_eq!(f.since, Some(now - chrono::Duration::days(7)));
        assert!(!f.hide_unchanged, "a search includes unchanged runs");
        assert_eq!(f.text.as_deref(), Some("#912"));
        // Unknown values fall back to "any"; odd page sizes to the default.
        let q = query("status=bogus&trigger=bogus&period=1y&per_page=7&msg=Saved");
        assert_eq!(q.filter(now), crate::db::RunFilter::default());
        assert_eq!(q.per_page(), RUNS_PER_PAGE);
        assert_eq!(query("per_page=100").per_page(), 100);
    }

    #[test]
    fn summary_text() {
        assert_eq!(runs_summary(1, 1, 1, 1, 0), "1 run");
        assert_eq!(runs_summary(1, 1, 12, 12, 0), "12 runs");
        assert_eq!(runs_summary(2, 4, 36, 912, 876), "Page 2 of 4 · 36 of 912 runs · 876 unchanged hidden");
    }

    #[test]
    fn plan_options_list_plans_then_tasks() {
        let with_runs = vec![
            ("check:pcloud".to_string(), "check".to_string(), "pcloud".to_string()),
            ("home".to_string(), "backup".to_string(), "pcloud".to_string()),
            ("old-plan".to_string(), "backup".to_string(), "pcloud".to_string()),
            ("prune:kdrive".to_string(), "prune".to_string(), "kdrive".to_string()),
            ("restore:1".to_string(), "restore".to_string(), "kdrive".to_string()),
            ("restore:2".to_string(), "restore".to_string(), "kdrive".to_string()),
            ("restore:3".to_string(), "restore".to_string(), "pcloud".to_string()),
        ];
        let opts = filter_plans(&with_runs, &[]);
        let labels: Vec<&str> = opts.iter().map(|o| o.1.as_str()).collect();
        assert_eq!(
            labels,
            ["home", "old-plan", "Check · pcloud", "Prune · kdrive", "Restore · kdrive", "Restore · pcloud"]
        );
        assert_eq!(opts[3].0, "prune:kdrive");
        assert_eq!(opts[4].0, "restore@kdrive");
    }

    #[test]
    fn deletions_are_named_after_the_plan() {
        let with_runs = vec![("delete:home".to_string(), "delete".to_string(), "pcloud".to_string())];
        assert_eq!(filter_plans(&with_runs, &[]), [("delete:home".to_string(), "Delete backups · home".to_string())]);
    }

    fn delete_dialog(count: usize) -> PlanDeleteBackupsTpl {
        PlanDeleteBackupsTpl {
            node_name: "nas".into(),
            gone: false,
            space_url: String::new(),
            unavailable: String::new(),
            repository: "rclone:pcloud:backup/n1".into(),
            count,
            oldest: "2026-01-02 01:00".into(),
            newest: "2026-12-19 01:00".into(),
            span_days: 351,
            paths: vec!["/home".into()],
            newest_size: "1.0 GiB".into(),
            newest_files: "12".into(),
            others: vec![],
            leftovers: vec![],
            orphans: vec![],
            source: "home".into(),
            copies: vec![],
            running: false,
        }
    }

    #[test]
    fn delete_dialog_describes_the_backups() {
        let html = delete_dialog(14).render().unwrap();
        for s in ["all 14 snapshots", "2026-01-02 01:00 – 2026-12-19 01:00", "(351 days)", "its only backups"] {
            assert!(html.contains(s), "{s}: {html}");
        }
        assert!(html.contains("empty afterwards") && html.contains(r#"type="password""#), "{html}");

        let mut t = delete_dialog(1);
        t.others = vec![("docs".into(), 3), ("etc".into(), 2)];
        t.copies = vec![("home-2".into(), "kdrive".into(), When::default())];
        let html = t.render().unwrap();
        assert!(html.contains("the only snapshot") && html.contains("docs (3), etc (2) – kept"), "{html}");
        assert!(html.contains("home-2 on kdrive") && !html.contains("its only backups"), "{html}");

        // Nothing to choose, and no password field, when the backups can't be deleted.
        let mut t = delete_dialog(0);
        t.unavailable = "There are none on pcloud.".into();
        let html = t.render().unwrap();
        assert!(html.contains("There are none on pcloud."), "{html}");
        assert!(!html.contains("password") && !html.contains(r#"value="delete""#), "{html}");
    }

    #[test]
    fn finds_snapshots_of_plans_that_are_gone() {
        let snap = |id: &str, time: &str, tags: &[&str], path: &str| -> SnapshotInfo {
            serde_json::from_value(serde_json::json!({
                "id": id, "short_id": id, "time": time, "hostname": "thor", "tags": tags, "paths": [path],
            }))
            .unwrap()
        };
        let snaps = [
            snap("1", "2026-11-29T22:16:00Z", &["skytender", "plan:thor-music"], "/music"),
            snap("2", "2026-11-29T22:20:00Z", &["skytender", "plan:thor-music"], "/music"),
            snap("3", "2026-12-01T01:00:00Z", &["skytender", "plan:docs"], "/docs"),
            snap("4", "2026-12-02T01:00:00Z", &["skytender", "plan:old-etc"], "/etc"),
            snap("5", "2026-12-03T01:00:00Z", &["by hand"], "/music"),
        ];
        let refs: Vec<&SnapshotInfo> = snaps.iter().collect();
        let got = leftovers(&refs, &["music".into(), "docs".into()], &["/music".into()]);
        let short: Vec<_> = got.iter().map(|l| (l.plan.as_str(), l.count, l.same_paths)).collect();
        assert_eq!(short, [("old-etc", 1, false), ("thor-music", 2, true)], "neither existing plans nor untagged ones");
        assert_eq!(got[1].oldest, snapshot_day(snaps[0].time));
        assert_eq!(got[1].newest, snapshot_day(snaps[1].time));
    }

    #[test]
    fn delete_dialog_offers_leftovers() {
        let left = |plan: &str, count, same_paths| Leftover {
            plan: plan.into(),
            count,
            oldest: "2026-11-29 23:16".into(),
            newest: "2026-11-29 23:20".into(),
            same_paths,
        };
        let mut t = delete_dialog(1);
        t.leftovers = vec![left("thor-\"music\"", 2, true), left("old-etc", 1, false)];
        let html = t.render().unwrap();
        assert!(html.contains(r#"name="leftover" value="thor-&#34;music&#34;""#), "{html}");
        assert!(html.contains("2 snapshots of") && html.contains("1 snapshot of"), "{html}");
        assert_eq!(html.matches("only freed if you delete").count(), 1, "{html}");
        assert!(!html.contains("checked"), "never preselected: {html}");
        assert!(!html.contains("empty afterwards"), "{html}");
        assert!(!delete_dialog(1).render().unwrap().contains("leftover"));

        let fields =
            [("backups", "delete"), ("target", "t"), ("leftover", "a"), ("leftover", "b, c"), ("leftover", "a")];
        let f = PlanDeleteForm::from_fields(fields.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect());
        assert_eq!((f.backups.as_str(), f.target.as_str()), ("delete", "t"));
        assert_eq!(f.leftovers, ["a", "b, c"]);

        assert_eq!(
            deleted_text("m", "pcloud", &[], &[]),
            "Plan m deleted. Its backups on pcloud are being removed, see “Recent runs”."
        );
        let text = deleted_text("m", "pcloud", &["a"], &["b"]);
        assert!(text.contains("and those left over from a are being") && text.ends_with("left over from b."), "{text}");
    }

    #[test]
    fn freed_space_text() {
        let r = |freed, remaining| space_text(&Reclaimable { snapshots: 1, freed, remaining });
        assert!(r(Some(2048), Some(0)).contains("everything in the repository"));
        assert!(r(Some(1 << 20), Some(1 << 20)).contains("of 2.0 MiB"), "{}", r(Some(1 << 20), Some(1 << 20)));
        assert!(r(None, None).contains("not reported"));
    }

    #[test]
    fn url_encoding() {
        assert_eq!(urlenc("my target/1"), "my%20target%2F1");
        assert_eq!(urlenc("a-b_c.d~e"), "a-b_c.d~e");
    }
}

#[cfg(test)]
#[path = "web_screenshots.rs"]
mod screenshots;
