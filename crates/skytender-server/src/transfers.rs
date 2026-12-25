//! Recent upload speeds from the existing agent polls. No extra requests or database history.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use skytender_proto::status::RunningJob;

const WINDOW_SECS: i64 = 30 * 60;
// Limit memory even if manual polls arrive much more often than scheduled ones.
const MAX_POINTS: usize = 1 + WINDOW_SECS as usize / crate::POLL_INTERVAL.as_secs() as usize;

#[derive(Default)]
pub(crate) struct Transfers {
    nodes: HashMap<String, HashMap<i64, Series>>,
}

struct Series {
    started: DateTime<Utc>,
    /// Server time (seconds), upload rate (Mbit/s).
    points: Vec<(i64, f64)>,
}

impl Transfers {
    pub fn record(&mut self, node: &str, jobs: &[RunningJob], now: i64) {
        let mut previous = self.nodes.remove(node).unwrap_or_default();
        for job in jobs.iter().filter(|j| !j.cancelling) {
            let Some(rate) = job.progress.as_ref().and_then(|p| p.transfer) else { continue };
            if !rate.current_mbit_s.is_finite() || rate.current_mbit_s < 0.0 {
                continue;
            }
            let mut series = previous
                .remove(&job.job_id)
                .filter(|s| s.started == job.started_at)
                .unwrap_or_else(|| Series { started: job.started_at, points: vec![] });
            let points = &mut series.points;
            // Do not draw a line across an outage or a backwards clock jump.
            if points.last().is_some_and(|(t, _)| now < *t || now - t >= crate::ONLINE_SECS) {
                points.clear();
            }
            // A config push can give us a second reading in the same second.
            points.retain(|(t, _)| *t < now && now - t <= WINDOW_SECS);
            points.push((now, rate.current_mbit_s));
            if points.len() > MAX_POINTS {
                points.remove(0);
            }
            self.nodes.entry(node.to_owned()).or_default().insert(job.job_id, series);
        }
    }

    pub fn samples(&self, node: &str, job: &RunningJob) -> &[(i64, f64)] {
        self.nodes
            .get(node)
            .and_then(|jobs| jobs.get(&job.job_id))
            .filter(|s| s.started == job.started_at)
            .map_or(&[], |s| s.points.as_slice())
    }

    /// Also discard nodes that disappeared or are no longer reachable.
    pub fn prune(&mut self, now: i64) {
        self.nodes.retain(|_, jobs| {
            jobs.values().any(|s| s.points.last().is_some_and(|(t, _)| now - t < crate::ONLINE_SECS))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skytender_proto::status::{JobKind, Progress, Transfer, Trigger};

    #[test]
    fn history_follows_the_job_and_only_keeps_recent_measurements() {
        let mut rates = Transfers::default();
        let mut job = RunningJob {
            job_id: 1,
            kind: JobKind::Backup,
            plan: "home".into(),
            target: "cloud".into(),
            trigger: Trigger::Manual,
            initial: false,
            started_at: Utc::now(),
            progress: Some(Progress {
                transfer: Some(Transfer { current_mbit_s: 15.0, ..Default::default() }),
                ..Default::default()
            }),
            cancelling: false,
        };
        let mut other = job.clone();
        other.job_id = 2;
        for i in 0..100 {
            rates.record("a", &[job.clone(), other.clone()], i * 30);
        }
        let samples = rates.samples("a", &job);
        assert_eq!(samples.len(), 61);
        assert_eq!(samples[0], (1170, 15.0));
        assert!(rates.samples("b", &job).is_empty());
        rates.record("a", &[job.clone(), other.clone()], 2970);
        assert_eq!(rates.samples("a", &job).len(), 61);
        job.started_at += chrono::Duration::minutes(1);
        assert!(rates.samples("a", &job).is_empty());
        rates.record("a", &[job.clone()], 3000);
        assert_eq!(rates.samples("a", &job), [(3000, 15.0)]);
        assert!(rates.samples("a", &other).is_empty());
        rates.record("a", &[job.clone()], 3300);
        assert_eq!(rates.samples("a", &job), [(3300, 15.0)]);
        rates.prune(3421);
        assert!(rates.samples("a", &job).is_empty());
        rates.record("a", &[job.clone()], 3500);
        job.cancelling = true;
        rates.record("a", &[job.clone()], 3530);
        assert!(rates.samples("a", &job).is_empty());
    }
}
