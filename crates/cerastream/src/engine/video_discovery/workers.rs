//! Native probe ownership. A worker sends no events and never owns the engine.

use std::io;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Instant;

use cerastream_core::sources::{any_degenerate, DiscoveredDevice, DvProbe};

use super::{probe, Attachment, RefuseProbe, NATIVE_BOUND};

pub(super) struct Worker {
    pub id: String,
    pub attachment: Attachment,
    pub timeout_reported: bool,
    entered: Arc<OnceLock<Instant>>,
    answer: Receiver<Completed>,
    completed: Option<Completed>,
}

pub(super) enum Job {
    Caps(Box<DiscoveredDevice>),
    Timings(Box<DiscoveredDevice>),
}

impl Job {
    fn row(&self) -> &DiscoveredDevice {
        match self {
            Self::Caps(row) | Self::Timings(row) => row,
        }
    }
}

pub(super) enum Answer {
    Caps(Option<Box<DiscoveredDevice>>),
    Timings(Option<DvProbe>),
    Refused,
    Replaced,
}

pub(super) struct Completed {
    pub at: Instant,
    pub answer: Answer,
}

pub(super) struct ProbeTarget {
    pub attachment: Attachment,
    pub deadline: Instant,
    pub refuse: RefuseProbe,
    #[cfg(test)]
    pub clock: Option<Instant>,
}

pub(super) struct Entry<'a> {
    target: &'a ProbeTarget,
    entered: &'a OnceLock<Instant>,
}

impl Entry<'_> {
    pub(super) fn may_open(&self) -> bool {
        self.target.now() < self.target.deadline
    }

    /// Only a confirmed descriptor starts the quarantine clock.
    pub(super) fn begin(&self) -> bool {
        self.entered.set(self.target.now()).is_ok()
    }
}

impl ProbeTarget {
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(clock) = self.clock {
            return clock;
        }
        Instant::now()
    }
}

impl Worker {
    pub(super) fn spawn(
        target: ProbeTarget,
        job: Job,
        probe: impl Fn(Job, &Attachment, &Entry<'_>) -> Answer + Send + 'static,
    ) -> io::Result<Self> {
        let id = job.row().id.clone();
        let candidate = target.attachment.clone();
        let attachment = target.attachment.clone();
        let (done, answer) = mpsc::channel();
        let entered = Arc::new(OnceLock::new());
        let native_entry = Arc::clone(&entered);
        thread::Builder::new()
            .name("v4l2-probe".into())
            .spawn(move || {
                let answer = if (target.refuse)(job.row()) || target.now() >= target.deadline {
                    Answer::Refused
                } else {
                    probe(
                        job,
                        &candidate,
                        &Entry {
                            target: &target,
                            entered: &native_entry,
                        },
                    )
                };
                let _ = done.send(Completed {
                    at: target.now(),
                    answer,
                });
            })?;
        Ok(Self {
            id,
            attachment,
            timeout_reported: false,
            entered,
            answer,
            completed: None,
        })
    }

    pub(super) fn driver_timed_out(&self, at: Instant) -> bool {
        self.entered
            .get()
            .is_some_and(|entered| at.saturating_duration_since(*entered) >= NATIVE_BOUND)
    }

    pub(super) fn completed(&mut self) -> Option<Result<Completed, TryRecvError>> {
        if let Some(answer) = self.completed.take() {
            return Some(Ok(answer));
        }
        match self.answer.try_recv() {
            Err(TryRecvError::Empty) => None,
            result => Some(result),
        }
    }

    #[cfg(test)]
    pub(super) fn receive_exact(&mut self, bound: std::time::Duration) -> Instant {
        let result = self.answer.recv_timeout(bound).expect("exact probe result");
        let at = result.at;
        self.completed = Some(result);
        at
    }
}

pub(super) fn native_probe(job: Job, attachment: &Attachment, entry: &Entry<'_>) -> Answer {
    if !attachment.still_present(&job.row().id) {
        return Answer::Replaced;
    }
    match job {
        Job::Caps(row) => {
            let Some(source) = probe::source(&row) else {
                return Answer::Refused;
            };
            Answer::Caps(probe::enumerate(*row, &source, attachment, entry).map(Box::new))
        }
        Job::Timings(row) => {
            let Some(path) = row
                .path
                .as_deref()
                .filter(|_| any_degenerate(&row.caps_entries))
            else {
                return Answer::Timings(None);
            };
            Answer::Timings(probe::timings(path, attachment, entry))
        }
    }
}
