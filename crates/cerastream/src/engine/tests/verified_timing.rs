//! Private to one synthetic engine. Never retain proof bytes or device reports.
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

type Stages = Mutex<Vec<(Instant, &'static str)>>;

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
        if let Some(stages) = &self.0 {
            stages.lock().push((Instant::now(), stage));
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
            .map(|(at, stage)| (at.saturating_duration_since(self.start), *stage))
            .collect()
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
            for (at, stage) in rows {
                eprintln!("  +{:?} {stage}", at.saturating_duration_since(self.start));
            }
        }
    }
}
