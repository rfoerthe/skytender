//! Alerts: evaluating, opening/closing, reporting by email.
//!
//! | Kind | Key | Condition |
//! |---|---|---|
//! | `unreachable` | `unreachable:<node>` | Node not reached for longer than `alert_unreachable_hours` (168 h) |
//! | `failed` | `failed:<node>:<plan>` | ≥ 2 consecutive failures |
//! | `overdue` | `overdue:<node>:<plan>` | last success older than 1.5 × cron interval or 3 × `every` |
//! | `remote` | `remote:<node>:<target>` | rclone remote missing on the Node |
//! | `config` | `config:<node>` | config rejected / epoch conflict (set by the poller) |
//! | `rclone` | `rclone-token:<remote>` | central OAuth token can't be refreshed (set by [`crate::rclone::refresh_due`]) |

use std::collections::HashSet;
use std::str::FromStr;

use chrono::{DateTime, Local, TimeDelta, Utc};
use croner::Cron;
use skytender_proto::config::Plan;

use crate::State;
use crate::db::NodeState;

struct Want {
    key: String,
    kind: &'static str,
    node: String,
    plan: Option<String>,
    msg: String,
}

/// How old may the last success be?
pub fn overdue_threshold(plan: &Plan, now: DateTime<Utc>) -> Option<TimeDelta> {
    if let Some(expr) = &plan.schedule.cron {
        let cron = Cron::from_str(expr).ok()?;
        let l = now.with_timezone(&Local);
        let a = cron.find_next_occurrence(&l, false).ok()?;
        let b = cron.find_next_occurrence(&a, false).ok()?;
        let interval = b - a;
        return Some(interval + interval / 2);
    }
    let every = TimeDelta::from_std(plan.schedule.every?).ok()?;
    Some(every * 3)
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
            if let Some(limit) = overdue_threshold(p, now) {
                let since = ps.and_then(|x| x.last_success).or(n.paired_at).unwrap_or(now);
                if now - since > limit {
                    let last = ps
                        .and_then(|x| x.last_success)
                        .map(|t| t.with_timezone(&Local).format("%m-%d %H:%M").to_string());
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
        let new = crate::lock(&st.mem_alerts).insert(key.to_string(), msg.to_string()).is_none();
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

pub async fn clear(st: &State, key: &str) {
    if st.mode() != crate::role::Mode::Active {
        let old = crate::lock(&st.mem_alerts).remove(key);
        if let Some(msg) = old {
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

    #[test]
    fn thresholds() {
        let now = Utc::now();
        let daily = plan(r#"{"name":"p","source":"s","target":"t","schedule":{"cron":"0 1 * * *"}}"#);
        assert_eq!(overdue_threshold(&daily, now), Some(TimeDelta::hours(36)));
        let weekly = plan(r#"{"name":"p","source":"s","target":"t","schedule":{"cron":"0 3 * * 0"}}"#);
        assert_eq!(overdue_threshold(&weekly, now), Some(TimeDelta::hours(252)));
        let laptop = plan(r#"{"name":"p","source":"s","target":"t","schedule":{"every":"24h"}}"#);
        assert_eq!(overdue_threshold(&laptop, now), Some(TimeDelta::hours(72)));
    }
}
