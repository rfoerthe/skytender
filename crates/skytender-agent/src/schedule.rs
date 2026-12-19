//! Pure scheduler logic (no I/O, explicit clock → easy to test).
//!
//! * **Cron plans:** every slot is served exactly once. If at least one new slot
//!   has passed since the last served slot (`last_slot`), the plan is due, no
//!   matter how many slots were missed (catch-up only **once**). Failed runs are
//!   retried after `retry_delay` up to `max_retries` times; interrupted runs always.
//! * **Opportunistic plans (`every`):** due as soon as the last success is
//!   older than `every` and the current time is inside the window.
//! * **Cancelled runs** are not retried: a cron plan waits for its next slot,
//!   an `every` plan for one interval after the cancel.
//!
//! Conditions (AC power, battery, wake delay) postpone a due run
//! but don't use up a slot.

use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Local, TimeZone, Utc};
use croner::Cron;
use skytender_proto::TimeWindow;
use skytender_proto::config::{Conditions, Schedule};
use skytender_proto::status::{JobStatus, PowerInfo, Trigger};

/// Persisted state of a plan (table `plan_state`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlanState {
    /// Last served cron slot.
    pub last_slot: Option<DateTime<Utc>>,
    pub last_attempt: Option<DateTime<Utc>>,
    pub last_finished: Option<DateTime<Utc>>,
    /// Start time of the last successful run (≈ snapshot time).
    pub last_success: Option<DateTime<Utc>>,
    pub last_status: Option<JobStatus>,
    pub last_trigger: Option<Trigger>,
    /// Failures since the last slot (for the retry limit).
    pub slot_failures: u32,
    /// Consecutive failures (for alerts).
    pub consecutive_failures: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    pub delay: Duration,
    pub max_retries: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    /// Nothing to do.
    Idle,
    /// Plan seen for the first time: record the current slot as "served"
    /// so the past isn't replayed.
    InitSlot(DateTime<Utc>),
    Due {
        trigger: Trigger,
        /// New cron slot served by this run.
        slot: Option<DateTime<Utc>>,
    },
}

/// A cron run at least this late counts as a "catch-up".
const CATCH_UP_GRACE: chrono::TimeDelta = chrono::TimeDelta::minutes(2);

#[derive(Clone, Debug)]
pub enum CompiledSchedule {
    Cron(Box<Cron>),
    Every { every: Duration, window: Option<TimeWindow> },
}

impl CompiledSchedule {
    pub fn compile(s: &Schedule) -> Result<Self, String> {
        match (&s.cron, s.every) {
            (Some(_), Some(_)) => Err("specify only one of 'cron' or 'every'".into()),
            (None, None) => Err("'cron' or 'every' is missing".into()),
            (Some(expr), None) => {
                if s.window.is_some() {
                    return Err("'window' only applies to 'every' plans".into());
                }
                let cron = Cron::from_str(expr).map_err(|e| format!("cron expression '{expr}': {e}"))?;
                Ok(CompiledSchedule::Cron(Box::new(cron)))
            }
            (None, Some(every)) => {
                if every < Duration::from_secs(60) {
                    return Err("'every' must be at least 1 minute".into());
                }
                Ok(CompiledSchedule::Every { every, window: s.window })
            }
        }
    }

    pub fn evaluate(&self, st: &PlanState, now: DateTime<Utc>, retry: RetryPolicy) -> Decision {
        match self {
            CompiledSchedule::Cron(cron) => {
                let Some(latest) = latest_slot(cron, now) else { return Decision::Idle };
                match st.last_slot {
                    None => Decision::InitSlot(latest),
                    Some(served) if latest > served => {
                        let trigger = if now - latest > CATCH_UP_GRACE { Trigger::CatchUp } else { Trigger::Schedule };
                        Decision::Due { trigger, slot: Some(latest) }
                    }
                    Some(_) => match retry_at(st, retry, true) {
                        Some(at) if now >= at => Decision::Due { trigger: Trigger::Retry, slot: None },
                        _ => Decision::Idle,
                    },
                }
            }
            CompiledSchedule::Every { every, window } => {
                if let Some(w) = window
                    && !w.contains(now.with_timezone(&Local).time())
                {
                    return Decision::Idle;
                }
                let due_at = every_due(st, *every);
                if due_at.is_some_and(|d| now < d) {
                    return Decision::Idle;
                }
                match retry_at(st, retry, false) {
                    Some(at) if now < at => Decision::Idle,
                    Some(_) => Decision::Due { trigger: Trigger::Retry, slot: None },
                    None => Decision::Due { trigger: Trigger::Schedule, slot: None },
                }
            }
        }
    }

    /// Next scheduled time (for the status display; conditions are not taken into account).
    pub fn next_due(&self, st: &PlanState, now: DateTime<Utc>, retry: RetryPolicy) -> Option<DateTime<Utc>> {
        match self.evaluate(st, now, retry) {
            Decision::Due { .. } => return Some(now),
            Decision::InitSlot(_) | Decision::Idle => {}
        }
        match self {
            CompiledSchedule::Cron(cron) => {
                let next =
                    cron.find_next_occurrence(&now.with_timezone(&Local), false).ok().map(|t| t.with_timezone(&Utc));
                let retry = retry_at(st, retry, true).filter(|_| st.last_slot.is_some());
                match (next, retry) {
                    (Some(n), Some(r)) => Some(n.min(r)),
                    (n, r) => n.or(r),
                }
            }
            CompiledSchedule::Every { every, window } => {
                let mut at = every_due(st, *every).unwrap_or(now).max(now);
                if let Some(r) = retry_at(st, retry, false) {
                    at = at.max(r);
                }
                Some(match window {
                    Some(w) => next_in_window(at, w),
                    None => at,
                })
            }
        }
    }
}

/// Latest cron slot ≤ `now` (evaluated in local time).
fn latest_slot(cron: &Cron, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    cron.find_previous_occurrence(&now.with_timezone(&Local), true).ok().map(|t| t.with_timezone(&Utc))
}

/// When an `every` plan is due again: one interval after the last success, and after a
/// cancelled run also one interval after the cancel.
fn every_due(st: &PlanState, every: Duration) -> Option<DateTime<Utc>> {
    let after_success = st.last_success.map(|s| s + every);
    let after_cancel = (st.last_status == Some(JobStatus::Cancelled))
        .then(|| st.last_finished.or(st.last_attempt))
        .flatten()
        .map(|t| t + every);
    after_success.max(after_cancel)
}

/// When a retry is allowed after a failure/interruption.
/// `None`: no retry needed (last run ok, manual, or limit reached).
fn retry_at(st: &PlanState, retry: RetryPolicy, limit: bool) -> Option<DateTime<Utc>> {
    let status = st.last_status?;
    if status.is_ok()
        || matches!(status, JobStatus::Running | JobStatus::Cancelled)
        || st.last_trigger == Some(Trigger::Manual)
    {
        return None;
    }
    if limit && status == JobStatus::Failed && st.slot_failures > retry.max_retries {
        return None;
    }
    let delay = chrono::TimeDelta::from_std(retry.delay).unwrap_or(chrono::TimeDelta::MAX);
    Some(st.last_finished.or(st.last_attempt)? + delay)
}

/// Earliest time ≥ `at` that falls inside the daily window.
fn next_in_window(at: DateTime<Utc>, w: &TimeWindow) -> DateTime<Utc> {
    let local = at.with_timezone(&Local);
    if w.contains(local.time()) {
        return at;
    }
    let mut day = local.date_naive();
    if local.time() >= w.start {
        day = day.succ_opt().unwrap_or(day);
    }
    local_at(day.and_time(w.start)).unwrap_or(at)
}

fn local_at(naive: chrono::NaiveDateTime) -> Option<DateTime<Utc>> {
    Local.from_local_datetime(&naive).earliest().map(|t| t.with_timezone(&Utc))
}

/// Checks the laptop conditions. `Some(reason)` if the run has to wait.
pub fn blocked_by(
    c: &Conditions,
    power: Option<PowerInfo>,
    awake_since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<String> {
    if let Some(delay) = c.wake_delay {
        let delay = chrono::TimeDelta::from_std(delay).unwrap_or(chrono::TimeDelta::MAX);
        let ready = awake_since + delay;
        if now < ready {
            let rest = (ready - now).num_seconds().max(0);
            return Some(format!("Wake delay, {} min left", (rest + 59) / 60));
        }
    }
    let power = power?;
    if c.ac_only && !power.on_ac {
        return Some("On battery (plan runs on AC power only)".into());
    }
    if let (Some(min), false, Some(pct)) = (c.min_battery, power.on_ac, power.battery_percent)
        && pct < min
    {
        return Some(format!("Battery {pct}% < {min}%"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    const RETRY: RetryPolicy = RetryPolicy { delay: Duration::from_secs(1800), max_retries: 2 };

    fn cron(expr: &str) -> CompiledSchedule {
        CompiledSchedule::compile(&Schedule { cron: Some(expr.into()), ..Default::default() }).unwrap()
    }
    fn every(h: u64) -> CompiledSchedule {
        CompiledSchedule::compile(&Schedule { every: Some(Duration::from_secs(h * 3600)), ..Default::default() })
            .unwrap()
    }
    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn compile_validation() {
        assert!(CompiledSchedule::compile(&Schedule::default()).is_err());
        assert!(
            CompiledSchedule::compile(&Schedule {
                cron: Some("0 1 * * *".into()),
                every: Some(Duration::from_secs(3600)),
                window: None
            })
            .is_err()
        );
        assert!(CompiledSchedule::compile(&Schedule { cron: Some("nonsense".into()), ..Default::default() }).is_err());
        assert!(
            CompiledSchedule::compile(&Schedule { every: Some(Duration::from_secs(5)), ..Default::default() }).is_err()
        );
    }

    #[test]
    fn cron_new_plan_does_not_replay_history() {
        let s = cron("*/10 * * * *");
        let now = utc("2026-11-29T12:34:00Z");
        assert_eq!(s.evaluate(&PlanState::default(), now, RETRY), Decision::InitSlot(utc("2026-11-29T12:30:00Z")));
    }

    #[test]
    fn cron_fires_on_new_slot() {
        let s = cron("*/10 * * * *");
        let st = PlanState { last_slot: Some(utc("2026-11-29T12:30:00Z")), ..Default::default() };
        assert_eq!(s.evaluate(&st, utc("2026-11-29T12:39:59Z"), RETRY), Decision::Idle);
        assert_eq!(
            s.evaluate(&st, utc("2026-11-29T12:40:05Z"), RETRY),
            Decision::Due { trigger: Trigger::Schedule, slot: Some(utc("2026-11-29T12:40:00Z")) }
        );
    }

    #[test]
    fn cron_catch_up_only_once() {
        // Machine was off for 5 hours: many slots missed → exactly one catch-up run
        let s = cron("*/10 * * * *");
        let st = PlanState { last_slot: Some(utc("2026-11-29T07:30:00Z")), ..Default::default() };
        let now = utc("2026-11-29T12:34:00Z");
        let d = s.evaluate(&st, now, RETRY);
        assert_eq!(d, Decision::Due { trigger: Trigger::CatchUp, slot: Some(utc("2026-11-29T12:30:00Z")) });
        // after the start the latest slot is served → not due again
        let st2 = PlanState {
            last_slot: Some(utc("2026-11-29T12:30:00Z")),
            last_attempt: Some(now),
            last_status: Some(JobStatus::Running),
            ..Default::default()
        };
        assert_eq!(s.evaluate(&st2, now + TimeDelta::minutes(1), RETRY), Decision::Idle);
    }

    #[test]
    fn cron_retry_after_failure_with_limit() {
        let s = cron("0 * * * *");
        let fin = utc("2026-11-29T12:05:00Z");
        let mut st = PlanState {
            last_slot: Some(utc("2026-11-29T12:00:00Z")),
            last_attempt: Some(utc("2026-11-29T12:00:01Z")),
            last_finished: Some(fin),
            last_status: Some(JobStatus::Failed),
            last_trigger: Some(Trigger::Schedule),
            slot_failures: 1,
            consecutive_failures: 1,
            ..Default::default()
        };
        assert_eq!(s.evaluate(&st, fin + TimeDelta::minutes(10), RETRY), Decision::Idle);
        assert_eq!(
            s.evaluate(&st, fin + TimeDelta::minutes(31), RETRY),
            Decision::Due { trigger: Trigger::Retry, slot: None }
        );
        st.slot_failures = 3; // 1 run + 2 retries failed → limit reached
        assert_eq!(s.evaluate(&st, fin + TimeDelta::minutes(31), RETRY), Decision::Idle);
        // the next slot still runs
        assert!(matches!(
            s.evaluate(&st, utc("2026-11-29T13:00:30Z"), RETRY),
            Decision::Due { trigger: Trigger::Schedule, .. }
        ));
    }

    #[test]
    fn cron_interrupted_always_retried_manual_failure_not() {
        let s = cron("0 * * * *");
        let fin = utc("2026-11-29T12:05:00Z");
        let mut st = PlanState {
            last_slot: Some(utc("2026-11-29T12:00:00Z")),
            last_finished: Some(fin),
            last_status: Some(JobStatus::Interrupted),
            last_trigger: Some(Trigger::Schedule),
            slot_failures: 99,
            ..Default::default()
        };
        let later = fin + TimeDelta::minutes(31);
        assert_eq!(s.evaluate(&st, later, RETRY), Decision::Due { trigger: Trigger::Retry, slot: None });
        st.last_status = Some(JobStatus::Failed);
        st.last_trigger = Some(Trigger::Manual);
        st.slot_failures = 0;
        assert_eq!(s.evaluate(&st, later, RETRY), Decision::Idle);
    }

    #[test]
    fn every_first_run_immediately_then_interval() {
        let s = every(24);
        let now = utc("2026-11-29T12:00:00Z");
        assert_eq!(
            s.evaluate(&PlanState::default(), now, RETRY),
            Decision::Due { trigger: Trigger::Schedule, slot: None }
        );
        let st = PlanState {
            last_success: Some(now),
            last_status: Some(JobStatus::Success),
            last_finished: Some(now + TimeDelta::hours(1)),
            ..Default::default()
        };
        assert_eq!(s.evaluate(&st, now + TimeDelta::hours(23), RETRY), Decision::Idle);
        assert_eq!(
            s.evaluate(&st, now + TimeDelta::hours(24), RETRY),
            Decision::Due { trigger: Trigger::Schedule, slot: None }
        );
        assert_eq!(s.next_due(&st, now + TimeDelta::hours(2), RETRY), Some(now + TimeDelta::hours(24)));
    }

    #[test]
    fn every_backs_off_after_failure_without_limit() {
        let s = every(24);
        let fin = utc("2026-11-29T12:00:00Z");
        let st = PlanState {
            last_finished: Some(fin),
            last_status: Some(JobStatus::Failed),
            last_trigger: Some(Trigger::Schedule),
            slot_failures: 50,
            ..Default::default()
        };
        assert_eq!(s.evaluate(&st, fin + TimeDelta::minutes(5), RETRY), Decision::Idle);
        assert_eq!(
            s.evaluate(&st, fin + TimeDelta::minutes(30), RETRY),
            Decision::Due { trigger: Trigger::Retry, slot: None }
        );
    }

    #[test]
    fn cron_cancelled_waits_for_next_slot() {
        let s = cron("0 * * * *");
        let fin = utc("2026-11-29T12:05:00Z");
        let st = PlanState {
            last_slot: Some(utc("2026-11-29T12:00:00Z")),
            last_finished: Some(fin),
            last_status: Some(JobStatus::Cancelled),
            last_trigger: Some(Trigger::Schedule),
            ..Default::default()
        };
        assert_eq!(s.evaluate(&st, fin + TimeDelta::minutes(40), RETRY), Decision::Idle, "no retry after a cancel");
        assert!(matches!(
            s.evaluate(&st, utc("2026-11-29T13:00:30Z"), RETRY),
            Decision::Due { trigger: Trigger::Schedule, .. }
        ));
        assert_eq!(s.next_due(&st, fin, RETRY), Some(utc("2026-11-29T13:00:00Z")));
    }

    #[test]
    fn every_cancelled_waits_one_interval() {
        let s = every(6);
        let success = utc("2026-11-28T12:00:00Z");
        let fin = utc("2026-11-29T12:00:00Z");
        let st = PlanState {
            last_success: Some(success),
            last_finished: Some(fin),
            last_status: Some(JobStatus::Cancelled),
            last_trigger: Some(Trigger::Schedule),
            ..Default::default()
        };
        // the last success is long overdue, but the cancel holds the plan for one interval
        assert_eq!(s.evaluate(&st, fin + TimeDelta::minutes(1), RETRY), Decision::Idle);
        assert_eq!(s.evaluate(&st, fin + TimeDelta::hours(5), RETRY), Decision::Idle);
        assert_eq!(
            s.evaluate(&st, fin + TimeDelta::hours(6), RETRY),
            Decision::Due { trigger: Trigger::Schedule, slot: None }
        );
        assert_eq!(s.next_due(&st, fin, RETRY), Some(fin + TimeDelta::hours(6)));
        // never succeeded: same rule
        let st = PlanState { last_success: None, ..st };
        assert_eq!(s.evaluate(&st, fin + TimeDelta::hours(1), RETRY), Decision::Idle);
    }

    #[test]
    fn every_respects_window() {
        // Windows that reliably exclude or include the current local time
        let now = Utc::now();
        let t = now.with_timezone(&Local).time();
        let out = TimeWindow { start: t + TimeDelta::hours(2), end: t + TimeDelta::hours(3) };
        let inside = TimeWindow { start: t - TimeDelta::minutes(30), end: t + TimeDelta::minutes(30) };
        let mk = |w| CompiledSchedule::Every { every: Duration::from_secs(3600), window: Some(w) };
        assert_eq!(mk(out).evaluate(&PlanState::default(), now, RETRY), Decision::Idle);
        let next = mk(out).next_due(&PlanState::default(), now, RETRY).unwrap();
        let delta = next - now;
        assert!(delta > TimeDelta::minutes(110) && delta < TimeDelta::minutes(130), "{delta}");
        assert!(matches!(mk(inside).evaluate(&PlanState::default(), now, RETRY), Decision::Due { .. }));
    }

    #[test]
    fn conditions() {
        let now = utc("2026-11-29T12:00:00Z");
        let awake = now - TimeDelta::minutes(3);
        let c = Conditions { ac_only: true, min_battery: None, wake_delay: Some(Duration::from_secs(600)) };
        let ac = Some(PowerInfo { on_ac: true, battery_percent: Some(80) });
        let batt = Some(PowerInfo { on_ac: false, battery_percent: Some(30) });
        assert_eq!(blocked_by(&c, ac, awake, now).as_deref(), Some("Wake delay, 7 min left"));
        assert_eq!(blocked_by(&c, ac, now - TimeDelta::minutes(11), now), None);
        assert!(blocked_by(&c, batt, now - TimeDelta::hours(1), now).unwrap().contains("AC power"));
        let c2 = Conditions { ac_only: false, min_battery: Some(40), wake_delay: None };
        assert!(blocked_by(&c2, batt, awake, now).unwrap().contains("30%"));
        assert_eq!(blocked_by(&c2, ac, awake, now), None);
        // Power status unknown (e.g. VM) → don't block
        assert_eq!(blocked_by(&c2, None, awake, now), None);
    }
}
