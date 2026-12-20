//! Private to one synthetic engine. Never retain proof bytes or device reports.
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// Each noted stage, with the receipt wait it ended when it ended one.
type Stages = Mutex<Vec<(Instant, &'static str, Option<Duration>)>>;

#[derive(Clone, Debug, Default)]
pub(in crate::engine) struct StartupTrace(Option<Arc<Stages>>);

impl StartupTrace {
    pub(in crate::engine) fn enabled(&self) -> bool {
        self.0.is_some()
    }

    pub(in crate::engine) fn enable(&mut self) {
        self.0 = Some(Arc::new(Mutex::new(Vec::with_capacity(48))));
    }

    pub(in crate::engine) fn note(&self, stage: &'static str) {
        self.push(stage, None);
    }

    /// A stage that ended a receipt wait, with the wait that receipt was given.
    pub(in crate::engine) fn note_wait(&self, stage: &'static str, wait: Duration) {
        self.push(stage, Some(wait));
    }

    fn push(&self, stage: &'static str, wait: Option<Duration>) {
        if let Some(stages) = &self.0 {
            stages.lock().push((Instant::now(), stage, wait));
        }
    }

    pub(in crate::engine) fn launch(&self, leg: &'static str, recycled: bool) -> LaunchReport {
        let stages = Arc::clone(self.0.as_ref().unwrap());
        stages.lock().clear();
        LaunchReport {
            stages,
            leg,
            recycled,
            start: Instant::now(),
        }
    }
}

pub(in crate::engine) struct LaunchReport {
    stages: Arc<Stages>,
    leg: &'static str,
    recycled: bool,
    start: Instant,
}

impl LaunchReport {
    /// The stages noted so far, as offsets from this launch's start.
    pub(in crate::engine) fn stages(&self) -> Vec<(Duration, &'static str)> {
        self.stages
            .lock()
            .iter()
            .map(|(at, stage, _)| (at.saturating_duration_since(self.start), *stage))
            .collect()
    }

    /// The wait the last `stage` noted had been given.
    pub(in crate::engine) fn applied(&self, stage: &str) -> Option<Duration> {
        self.stages
            .lock()
            .iter()
            .rev()
            .find(|(_, noted, _)| *noted == stage)
            .and_then(|(_, _, wait)| *wait)
    }
}

impl Drop for LaunchReport {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "verified startup leg={} recycled={} elapsed={:?}",
                self.leg,
                self.recycled,
                self.start.elapsed()
            );
            let rows = std::mem::take(&mut *self.stages.lock());
            for (at, stage, wait) in rows {
                let at = at.saturating_duration_since(self.start);
                match wait {
                    Some(wait) => eprintln!("  +{at:?} {stage} (waited up to {wait:?})"),
                    None => eprintln!("  +{at:?} {stage}"),
                }
            }
        }
    }
}
