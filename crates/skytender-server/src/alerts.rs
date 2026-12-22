//! Alerts: evaluating, opening/closing, reporting by email.
//!
//! | Kind | Key | Condition |
//! |---|---|---|
//! | `unreachable` | `unreachable:<node>` | Node not reached for longer than `alert_unreachable_hours` (168 h) |
//! | `failed` | `failed:<node>:<plan>` | ≥ 2 consecutive failures |
//! | `overdue` | `overdue:<node>:<plan>` | no success for half an interval after a missed cron slot, or for 3 × `every`; not while the Node is offline ([`overdue_at`]) |
//! | `remote` | `remote:<node>:<target>` | rclone remote missing on the Node |
//! | `config` | `config:<node>` | config rejected / epoch conflict (set by the poller) |
//! | `rclone` | `rclone-token:<remote>` | central OAuth token can't be refreshed (set by [`crate::rclone::refresh_due`]) |

use std::collections::HashSet;
use std::str::FromStr;

use chrono::{DateTime, Local, TimeDelta, TimeZone, Utc};
use croner::Cron;
use skytender_proto::TimeWindow;
use skytender_proto::config::Plan;

use crate::State;
use crate::db::{Alert, Db, NodeRow, NodeState};

struct Want {
    key: String,
    kind: &'static str,
    node: String,
    plan: Option<String>,
    msg: String,
}

/// Time online a Plan gets to catch up on a backup that became due while its Node was offline.
const CATCH_UP: TimeDelta = TimeDelta::hours(3);

/// When a Plan becomes overdue whose last success (or creation) was at `since`.
///
/// * cron: half an interval after the first slot missed since then. The interval is the shorter
///   gap next to that slot, so "Mon–Fri" doesn't wait for a run on Saturday, and "hourly from 9
///   to 17" doesn't wait for one at night.
/// * `every`: after three intervals. Time the Plan has to wait for its window to open is added.
///
/// If the Node was offline in between (`absences`: from, until; oldest first), the Plan isn't
/// overdue before the Node has been online for [`CATCH_UP`] since the backup became due. The time
/// online adds up, so a laptop that is only ever used briefly is reported in the end.
pub fn overdue_at(
    plan: &Plan,
    since: DateTime<Utc>,
    absences: &[(DateTime<Utc>, DateTime<Utc>)],
) -> Option<DateTime<Utc>> {
    let since = since.with_timezone(&Local);
    let window = plan.schedule.window;
    let opens = |t| window.map_or(t, |w| opens(w, t));
    let closed = |t: DateTime<Local>| window.is_some_and(|w| !w.contains(t.time()));
    // `due`: when the backup should have started; `limit`: when it is overdue on a Node that is always on
    let (due, limit) = if let Some(expr) = &plan.schedule.cron {
        let cron = Cron::from_str(expr).ok()?;
        let missed = cron.find_next_occurrence(&since, false).ok()?;
        let after = cron.find_next_occurrence(&missed, false).ok().map(|t| t - missed);
        let before = cron.find_previous_occurrence(&missed, false).ok().map(|t| missed - t);
        let interval = after.into_iter().chain(before).min()?;
        (missed, missed + interval / 2)
    } else {
        let every = TimeDelta::from_std(plan.schedule.every?).ok()?;
        let due = opens(since + every);
        let at = due + every * 2;
        // the last chance to run was before the window closed; allow for one after it reopens
        (due, if closed(at) { opens(at) + every } else { at })
    };
    let (mut at, mut online_since, mut left) = (limit, due, CATCH_UP);
    for (gone, back) in absences.iter().map(|(a, b)| (a.with_timezone(&Local), b.with_timezone(&Local))) {
        if back <= due {
            continue;
        }
        if gone >= at {
            break;
        }
        left = (left - (gone - online_since).max(TimeDelta::zero())).max(TimeDelta::zero());
        online_since = opens(back);
        let caught_up = online_since + left;
        at = limit.max(if closed(caught_up) { opens(caught_up) + left } else { caught_up });
    }
    Some(at.with_timezone(&Utc))
}

/// `t`, or when the window opens next if it is closed at `t`.
fn opens(w: TimeWindow, t: DateTime<Local>) -> DateTime<Local> {
    if w.contains(t.time()) {
        return t;
    }
    let day = t.date_naive() + TimeDelta::days((t.time() > w.start).into());
    // the clock change can skip the opening time; then an hour later is close enough
    let start = day.and_time(w.start);
    let local = |x| Local.from_local_datetime(&x).earliest();
    local(start).or_else(|| local(start + TimeDelta::hours(1))).unwrap_or(t)
}

/// Was an enabled Plan overdue when the Node was last contacted? Counted from its last success, but
/// not from before it got its current schedule and target ([`Db::plan_since`]).
///
/// While a Node is offline nothing changes: a Plan can't run then, and whether it did run before is
/// unknown. If the Node stays away, "unreachable" reports it.
pub fn is_overdue(db: &Db, n: &NodeRow, plan: &Plan, last_success: Option<DateTime<Utc>>) -> bool {
    let since = last_success.max(db.plan_since(&n.id, &plan.name).ok().flatten()).or(n.paired_at);
    let (true, Some(contact), Some(since)) = (plan.enabled, n.last_contact, since) else { return false };
    let overdue = |absences: &[_]| overdue_at(plan, since, absences).is_some_and(|t| contact > t);
    overdue(&[]) && overdue(&db.absences(&n.id).unwrap_or_default())
}

fn human(d: TimeDelta) -> String {
    let h = d.num_hours();
    if h >= 48 { format!("{} days", h / 24) } else { format!("{h} hours") }
}

/// Evaluates all paired Nodes and reconciles open alerts.
/// A standby only does this while the active server is down.
pub async fn evaluate(st: &State) {
    if st.mode() == crate::role::Mode::Standby && !crate::replica::active_down(st) {
        return;
    }
    let now = Utc::now();
    let unreachable_h: i64 =
        st.db.setting("alert_unreachable_hours").ok().flatten().and_then(|s| s.parse().ok()).unwrap_or(168);
    let mut want = Vec::new();
    let nodes = match st.db.nodes() {
        Ok(n) => n,
        Err(e) => {
            tracing::error!("alerts: {e:#}");
            return;
        }
    };
    for n in nodes.iter().filter(|n| n.state == NodeState::Paired) {
        let name = n.display_name().to_string();
        let reference = n.last_contact.or(n.paired_at).unwrap_or(now);
        if now - reference > TimeDelta::hours(unreachable_h) {
            want.push(Want {
                key: format!("unreachable:{}", n.id),
                kind: "unreachable",
                node: n.id.clone(),
                plan: None,
                msg: format!("Node {name} unreachable for {}", human(now - reference)),
            });
        }
        let Some(s) = &n.status else { continue };
        let plans = st.db.plans(&n.id).unwrap_or_default();
        for p in plans.iter().filter(|p| p.enabled) {
            let ps = s.agent.plans.iter().find(|x| x.name == p.name);
            if let Some(ps) = ps
                && ps.consecutive_failures >= 2
            {
                let last_err = st
                    .db
                    .recent_jobs(&n.id, 20)
                    .unwrap_or_default()
                    .into_iter()
                    .find(|j| {
                        j.plan == p.name
                            && !j.status.is_ok()
                            && j.status != skytender_proto::status::JobStatus::Cancelled
                    })
                    .and_then(|j| j.error)
                    .unwrap_or_default();
                want.push(Want {
                    key: format!("failed:{}:{}", n.id, p.name),
                    kind: "failed",
                    node: n.id.clone(),
                    plan: Some(p.name.clone()),
                    msg: format!(
                        "Plan {} on {name}: {} consecutive failures. Last error: {}",
                        p.name, ps.consecutive_failures, last_err
                    ),
                });
            }
            let last_success = ps.and_then(|x| x.last_success);
            if is_overdue(&st.db, n, p, last_success) {
                let last = last_success.map(|t| t.with_timezone(&Local).format("%m-%d %H:%M").to_string());
                want.push(Want {
                    key: format!("overdue:{}:{}", n.id, p.name),
                    kind: "overdue",
                    node: n.id.clone(),
                    plan: Some(p.name.clone()),
                    msg: format!(
                        "Plan {} on {name} overdue – last success: {}",
                        p.name,
                        last.unwrap_or_else(|| "never".into())
                    ),
                });
            }
        }
        // certificate is expiring (renewal didn't work)
        if let Some(until) = s.cert_not_after {
            let days = (until - now.timestamp()) / 86400;
            if days < 30 {
                want.push(Want {
                    key: format!("cert:{}", n.id),
                    kind: "cert",
                    node: n.id.clone(),
                    plan: None,
                    msg: format!("Certificate of {name} expires in {days} days – automatic renewal is failing"),
                });
            }
        }
        // restic too old
        if let Some(v) = s.agent.restic_version.as_deref().and_then(skytender_proto::api::restic_version)
            && v < skytender_proto::api::MIN_RESTIC
        {
            want.push(Want {
                key: format!("version:{}", n.id),
                kind: "version",
                node: n.id.clone(),
                plan: None,
                msg: format!(
                    "restic {}.{} on {name} is too old (at least {}.{} required) – install the official binary",
                    v.0,
                    v.1,
                    skytender_proto::api::MIN_RESTIC.0,
                    skytender_proto::api::MIN_RESTIC.1
                ),
            });
        }
        // Maintenance: failed check right away, prune after 2 failures
        for t in s.agent.plans.iter().filter(|t| t.kind.is_maintenance()) {
            let failed = t.last_status == Some(skytender_proto::status::JobStatus::Failed);
            let (alert, kind) = match t.kind {
                skytender_proto::status::JobKind::Prune => (t.consecutive_failures >= 2, "failed"),
                _ => (failed, "check"),
            };
            if alert {
                let last_err = st
                    .db
                    .recent_jobs(&n.id, 50)
                    .unwrap_or_default()
                    .into_iter()
                    .find(|j| {
                        j.plan == t.name
                            && !j.status.is_ok()
                            && j.status != skytender_proto::status::JobStatus::Cancelled
                    })
                    .and_then(|j| j.error)
                    .unwrap_or_default();
                want.push(Want {
                    key: format!("{kind}:{}:{}", n.id, t.name),
                    kind,
                    node: n.id.clone(),
                    plan: Some(t.name.clone()),
                    msg: format!("{} of Target {} on {name} failed: {last_err}", t.kind.label(), t.target),
                });
            }
        }
        // backups that should have been deleted are still there, and the agent has given up
        for j in st.db.failed_deletions(&n.id).unwrap_or_default() {
            let plan = j.plan.strip_prefix("delete:").unwrap_or(&j.plan);
            // a plan of that name looks after them again; without the target nobody can
            if plans.iter().any(|p| p.name == plan && p.target == j.target)
                || !matches!(st.db.target(&j.target), Ok(Some(_)))
            {
                continue;
            }
            want.push(Want {
                key: format!("delete:{}:{plan}:{}", n.id, j.target),
                kind: "delete",
                node: n.id.clone(),
                plan: Some(plan.to_string()),
                msg: format!(
                    "The backups of plan {plan} on {} couldn't be deleted on {name}: {}",
                    j.target,
                    j.error.as_deref().unwrap_or("unknown error")
                ),
            });
        }
        // missing rclone remotes
        {
            let mut seen = HashSet::new();
            for p in plans.iter().filter(|p| p.enabled) {
                let Ok(Some(t)) = st.db.target(&p.target) else { continue };
                if t.remote.starts_with(':') || !seen.insert(t.name.clone()) {
                    continue;
                }
                if !s.remotes.iter().any(|r| r == &t.remote) {
                    want.push(Want {
                        key: format!("remote:{}:{}", n.id, t.name),
                        kind: "remote",
                        node: n.id.clone(),
                        plan: None,
                        msg: format!(
                            "rclone remote '{}' (Target {}) is missing on {name} – add it to the central rclone.conf under Targets, or run `rclone config` on the Node",
                            t.remote, t.name
                        ),
                    });
                }
            }
        }
    }

    let wanted: HashSet<String> = want.iter().map(|w| w.key.clone()).collect();
    for w in want {
        raise(st, &w.key, w.kind, Some(&w.node), w.plan.as_deref(), &w.msg).await;
    }
    let open: Vec<String> = if st.mode() == crate::role::Mode::Active {
        st.db.open_alert_keys().unwrap_or_default()
    } else {
        crate::lock(&st.mem_alerts).keys().cloned().collect()
    };
    let paired = |id: &str| nodes.iter().any(|n| n.id == id && n.state == NodeState::Paired);
    for key in open {
        // config/server/rclone-token alerts are raised and cleared elsewhere (poller, promotion, token
        // refresh) – except that nobody polls a node that is gone or no longer paired
        let elsewhere = match key.strip_prefix("config:") {
            Some(node) => paired(node),
            None => ["server:", "rclone-token:"].iter().any(|p| key.starts_with(p)),
        };
        if !elsewhere && !wanted.contains(&key) {
            clear(st, &key).await;
        }
    }
}

/// Free-text notification (e.g. promotion).
pub async fn notify_text(st: &State, subject: &str, body: &str) {
    crate::mail::notify(st, subject, body).await;
}

/// Outside active mode, alerts live only in memory: on a standby the DB is regularly
/// overwritten by the replica, and a fenced server shouldn't write to "its" alert
/// history.
pub async fn raise(st: &State, key: &str, kind: &str, node: Option<&str>, plan: Option<&str>, msg: &str) {
    if st.mode() != crate::role::Mode::Active {
        let new = {
            let mut open = crate::lock(&st.mem_alerts);
            let old = open.get(key).map(|a| a.raised_at);
            let alert = Alert {
                id: 0,
                key: key.to_string(),
                kind: kind.to_string(),
                node_id: node.map(str::to_string),
                plan: plan.map(str::to_string),
                message: msg.to_string(),
                raised_at: old.unwrap_or_else(Utc::now),
                cleared_at: None,
            };
            open.insert(key.to_string(), alert);
            old.is_none()
        };
        if new {
            tracing::warn!(key, "alert ({}): {msg}", st.mode().label());
            crate::mail::notify(st, &format!("[Skytender] PROBLEM: {}", short(msg)), msg).await;
        }
        return;
    }
    match st.db.raise_alert(key, kind, node, plan, msg) {
        Ok(Some(a)) => {
            tracing::warn!(key, "alert: {}", a.message);
            crate::mail::notify(st, &format!("[Skytender] PROBLEM: {}", short(&a.message)), &a.message).await;
        }
        Ok(None) => {}
        Err(e) => tracing::error!("saving alert: {e:#}"),
    }
}

/// The active server is back: from now on it reports on the nodes again. What the standby had
/// found in the meantime is dropped without a word, since it isn't resolved.
pub fn hand_back(st: &State) {
    crate::lock(&st.mem_alerts).retain(|key, _| key.starts_with("server:"));
}

/// The alerts that are open from this server's point of view, newest first.
///
/// A standby has those of the active server in its copy of the DB; once that is down it judges
/// the nodes itself. The DB of a fenced server is outdated.
pub fn open(st: &State) -> Vec<Alert> {
    use crate::role::Mode;
    let mut alerts: Vec<Alert> = crate::lock(&st.mem_alerts).values().cloned().collect();
    let mode = st.mode();
    if mode == Mode::Active || (mode == Mode::Standby && !crate::replica::active_down(st)) {
        alerts.extend(st.db.open_alerts().unwrap_or_default());
    }
    alerts.sort_by(|a, b| (b.raised_at, &a.key).cmp(&(a.raised_at, &b.key)));
    alerts
}

pub async fn clear(st: &State, key: &str) {
    if st.mode() != crate::role::Mode::Active {
        let old = crate::lock(&st.mem_alerts).remove(key);
        if let Some(Alert { message: msg, .. }) = old {
            tracing::info!(key, "alert cleared: {msg}");
            crate::mail::notify(st, &format!("[Skytender] OK: {}", short(&msg)), &format!("Resolved: {msg}")).await;
        }
        return;
    }
    match st.db.clear_alert(key) {
        Ok(Some(a)) => {
            tracing::info!(key, "alert cleared: {}", a.message);
            crate::mail::notify(
                st,
                &format!("[Skytender] OK: {}", short(&a.message)),
                &format!("Resolved: {}", a.message),
            )
            .await;
        }
        Ok(None) => {}
        Err(e) => tracing::error!("closing alert: {e:#}"),
    }
}

fn short(s: &str) -> String {
    let first = s.split(['.', '–']).next().unwrap_or(s).trim();
    first.chars().take(90).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(json: &str) -> Plan {
        serde_json::from_str(json).unwrap()
    }

    /// Local time in December 2026 (the 18th is a Friday).
    fn at(day: u32, hour: u32, min: u32) -> DateTime<Utc> {
        Local.with_ymd_and_hms(2026, 12, day, hour, min, 0).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn cron_plans_are_overdue_after_a_missed_slot() {
        let due = |cron: &str, since| {
            let p = plan(&format!(r#"{{"name":"p","source":"s","target":"t","schedule":{{"cron":"{cron}"}}}}"#));
            overdue_at(&p, since, &[]).unwrap()
        };
        // regular schedules: 1.5 intervals after the run
        assert_eq!(due("0 1 * * *", at(8, 1, 0)), at(9, 13, 0));
        assert_eq!(due("0 3 * * 0", at(6, 3, 0)), at(16, 15, 0));
        assert_eq!(due("0 1 * * *", at(8, 20, 0)), at(9, 13, 0), "a run by hand in between doesn't matter");
        // Mon–Fri: not on the weekend, but as quickly as usual during the week
        assert_eq!(due("0 1 * * 1-5", at(18, 1, 0)), at(21, 13, 0));
        assert_eq!(due("0 1 * * 1-5", at(17, 1, 0)), at(18, 13, 0));
        // hourly from 9 to 17: not at night
        assert_eq!(due("0 9-17 * * *", at(8, 17, 0)), at(9, 9, 30));
        assert_eq!(due("0 9-17 * * *", at(8, 16, 0)), at(8, 17, 30));
        assert_eq!(due("0 1 1,15 * *", at(1, 1, 0)), at(22, 1, 0));
    }

    #[test]
    fn interval_plans_are_overdue_after_three_intervals() {
        let due = |schedule: &str, since| {
            let p = plan(&format!(r#"{{"name":"p","source":"s","target":"t","schedule":{{{schedule}}}}}"#));
            overdue_at(&p, since, &[]).unwrap()
        };
        assert_eq!(due(r#""every":"24h""#, at(8, 10, 0)), at(11, 10, 0));
        let hourly = r#""every":"1h","window":"08:00-23:00""#;
        assert_eq!(due(hourly, at(8, 10, 0)), at(8, 13, 0));
        assert_eq!(due(hourly, at(8, 22, 30)), at(9, 10, 0), "closed until 8, then two more intervals");
        assert_eq!(due(hourly, at(8, 21, 0)), at(9, 9, 0), "not while the window is closed");
        assert_eq!(due(r#""every":"24h","window":"22:00-06:00""#, at(8, 23, 0)), at(11, 23, 0));
    }

    #[test]
    fn plans_get_time_to_catch_up_after_an_absence() {
        let p = plan(r#"{"name":"p","source":"s","target":"t","schedule":{"every":"24h"}}"#);
        // last success on the 8th at 10:00, so due on the 9th and overdue on the 11th
        let due = |absences: &[_]| overdue_at(&p, at(8, 10, 0), absences).unwrap();
        let limit = at(11, 10, 0);
        assert_eq!(due(&[(at(8, 12, 0), at(9, 9, 0))]), limit, "back before the backup was due");
        assert_eq!(due(&[(at(8, 12, 0), at(10, 9, 0))]), limit, "back with plenty of time left");
        assert_eq!(due(&[(at(8, 12, 0), at(14, 9, 0))]), at(14, 12, 0), "back after the limit");
        assert_eq!(due(&[(at(8, 12, 0), at(11, 9, 0))]), at(11, 12, 0), "back shortly before the limit");
        assert_eq!(due(&[(at(12, 0, 0), at(14, 9, 0))]), limit, "was overdue before it went offline");
        assert_eq!(due(&[(at(10, 10, 0), at(14, 9, 0))]), at(14, 9, 0), "had its chance before");
        // online for an hour a day: the hours add up
        let daily = [(at(8, 12, 0), at(12, 9, 0)), (at(12, 10, 0), at(13, 9, 0)), (at(13, 10, 0), at(14, 9, 0))];
        assert_eq!(due(&daily), at(14, 10, 0));
    }

    #[test]
    fn catching_up_waits_for_the_window_too() {
        let json = r#"{"name":"p","source":"s","target":"t","schedule":{"every":"1h","window":"08:00-23:00"}}"#;
        let due = |back| overdue_at(&plan(json), at(8, 10, 0), &[(at(8, 10, 5), back)]).unwrap();
        assert_eq!(due(at(10, 9, 0)), at(10, 12, 0));
        assert_eq!(due(at(10, 2, 0)), at(10, 11, 0), "closed until 8");
        assert_eq!(due(at(10, 22, 0)), at(11, 11, 0), "closes before the time is up");
    }
}
