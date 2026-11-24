//! Bounded quarantine for a sidecar whose release did not complete when it was
//! retired, plus the per-target backoff that stops the meter re-opening a
//! target whose release keeps failing.
//!
//! Board evidence (task-35 follow-up, 2026-09-20/21): `reconcile` used to
//! retire the current live sidecar by simply overwriting or clearing
//! `self.live`, dropping whatever was there. [`MeterSidecarPipeline`]'s own
//! `Drop` drives its NULL transition on a scratch thread with a bounded wait —
//! but on TIMEOUT that thread keeps running, still holding a clone of the
//! `gst::Pipeline`, for as long as the transition takes to finish. Against a
//! capture node stuck permanently in an error state (the HDMI-RX case; the
//! same mechanism reproduces for ANY node that never lets its source element's
//! streaming task exit), that transition never finishes, so every retire that
//! landed on a plain drop abandoned one whole pipeline — GStreamer streaming
//! thread, PipeWire stream/node, ~8-9 fds — forever, and the reconcile loop
//! kept retrying the same target every cycle, leaking one more each time.
//!
//! [`super::AudioMeter::retire_sidecar`] is the fix's other half of this
//! module: instead of dropping, it polls once (non-blocking — see
//! [`MeterSidecar::poll_release`]) and, only if that poll is not already done,
//! quarantines the sidecar here rather than abandoning it to `Drop`.
//! [`super::AudioMeter::poll_quarantine`] reaps a quarantined entry the moment
//! its release actually completes, so a transition that eventually finishes is
//! reclaimed promptly. [`AudioMeter::target_blocked`] refuses to reopen a
//! target while its own quarantined release is still outstanding, which is
//! what turns "one abandoned pipeline every cycle" into "at most one
//! outstanding release per target, ever" — a constant cost instead of a linear
//! one. The consecutive-failure counter below adds the second half of the
//! fix's brief: once a target has failed to release cleanly
//! [`MAX_CONSECUTIVE_RELEASE_FAILURES`] times in a row, the meter stops
//! retrying it at all for [`RELEASE_BACKOFF_WINDOW`], rather than re-arming on
//! the very next reconcile the moment the quarantine happens to clear.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use cerastream_core::config::AudioBackend;
use cerastream_core::preview::MeterSidecar;

use crate::engine::meter_select::MeterTarget;

use super::{AudioMeter, SidecarFactory};

/// How many consecutive retirements of a target may fail to release cleanly
/// before the meter stops opening a fresh sidecar against it. Small on
/// purpose: a target that is genuinely wedged fails every single time, so this
/// exists to absorb a couple of merely-slow-but-real releases (a device that
/// takes slightly over [`crate::engine::audio_meter`]'s bounded window to
/// close) without mistaking them for a permanent fault.
const MAX_CONSECUTIVE_RELEASE_FAILURES: u32 = 3;

/// How long a target stays blocked once it trips the failure count. Long
/// enough that a wedged node cannot re-trip the breaker every reconcile tick
/// (which is what reproduced the original leak at a ~30 s cadence); short
/// enough that a target which genuinely recovers — a cable reseated, a service
/// restarted — is not locked out for the life of the process.
const RELEASE_BACKOFF_WINDOW: Duration = Duration::from_secs(300);

/// A sidecar retired while its release was still outstanding, retained (never
/// dropped) so [`AudioMeter::poll_quarantine`] can reap it the moment release
/// actually completes instead of abandoning it to `Drop`.
pub(super) struct Quarantined<S> {
    sidecar: S,
    backend: AudioBackend,
    target: String,
}

/// A target's recent release history: how many retirements in a row failed to
/// release cleanly, and — once that streak trips the breaker — the deadline
/// before the meter will try it again.
#[derive(Default)]
pub(super) struct TargetHealth {
    consecutive_failures: u32,
    blocked_until: Option<Instant>,
}

impl<F: SidecarFactory> AudioMeter<F> {
    /// Retire `self.live`, if any, through the quarantine. The single path
    /// every `self.live = …` retirement site goes through — never assign over
    /// or clear `self.live` directly, or the old sidecar's `Drop` may abandon
    /// its still-releasing pipeline exactly as described above.
    pub(super) fn retire_live(&mut self, now: Instant) {
        if let Some(live) = self.live.take() {
            self.retire_sidecar(
                live.host.into_sidecar(),
                live.backend,
                live.capture_target,
                now,
            );
        }
    }

    /// Retire one sidecar for `target`. A poll that completes immediately costs
    /// nothing (the pipeline is at NULL; dropping it here spawns no thread and
    /// releases every resource normally). A poll that has not completed is
    /// quarantined rather than dropped, and the target's failure streak is
    /// recorded so a target that keeps failing eventually backs off.
    pub(super) fn retire_sidecar(
        &mut self,
        mut sidecar: F::Sidecar,
        backend: AudioBackend,
        target: String,
        now: Instant,
    ) {
        let released_cleanly = sidecar.poll_release();
        self.record_release_outcome(&target, released_cleanly, now);
        if !released_cleanly {
            self.quarantine.push(Quarantined {
                sidecar,
                backend,
                target,
            });
        }
    }

    /// Poll every quarantined sidecar, reaping the ones whose release has since
    /// completed. Called on every tick so a transition that eventually
    /// finishes is reclaimed promptly rather than sitting quarantined for the
    /// life of the process.
    pub(super) fn poll_quarantine(&mut self) {
        self.quarantine
            .retain_mut(|quarantined| !quarantined.sidecar.poll_release());
    }

    /// Give every quarantined capture that cannot share its card with a launching
    /// program its bounded release; one that completes leaves the quarantine.
    pub(super) fn close_exclusive_quarantine(&mut self) {
        let mut quarantine = std::mem::take(&mut self.quarantine);
        quarantine.retain_mut(|held| !(self.exclusive(held.backend) && held.sidecar.close()));
        self.quarantine = quarantine;
    }

    /// Whether a quarantined capture may still hold a card a launching program needs.
    pub(super) fn exclusive_release_outstanding(&self) -> bool {
        self.quarantine
            .iter()
            .any(|held| self.exclusive(held.backend))
    }

    /// Whether `target` may currently be (re)opened. Blocked while its own
    /// quarantined release is still outstanding — the hard bound that caps the
    /// leak at one outstanding pipeline per target rather than one per retry —
    /// or while its consecutive-failure backoff has not yet elapsed.
    pub(super) fn target_blocked(&self, target: &str, now: Instant) -> bool {
        if self
            .quarantine
            .iter()
            .any(|quarantined| quarantined.target == target)
        {
            return true;
        }
        self.release_health
            .get(target)
            .and_then(|health| health.blocked_until)
            .is_some_and(|until| now < until)
    }

    /// Forget release history for targets no longer among the current
    /// candidates, mirroring [`super::demotion`]'s own retain rule: a demotion
    /// (and, here, a release-failure streak) lasts only as long as the device
    /// stays enumerated, so an unplug/replug always earns a fresh probe rather
    /// than inheriting a stale backoff for a device that is not even the same
    /// physical unit any more.
    pub(super) fn prune_release_health(&mut self, candidates: &[MeterTarget]) {
        self.release_health.retain(|target, _| {
            candidates
                .iter()
                .any(|candidate| &candidate.capture_target == target)
        });
    }

    fn record_release_outcome(&mut self, target: &str, released_cleanly: bool, now: Instant) {
        let health = self.release_health.entry(target.to_string()).or_default();
        if released_cleanly {
            *health = TargetHealth::default();
            return;
        }
        health.consecutive_failures += 1;
        if health.consecutive_failures >= MAX_CONSECUTIVE_RELEASE_FAILURES {
            let blocked_until = now + RELEASE_BACKOFF_WINDOW;
            health.blocked_until = Some(blocked_until);
            cerastream_core::jlog!(
                Info,
                "WARN meter-sidecar-backoff: {target} failed to release cleanly \
                 {} times in a row — pausing retries for {RELEASE_BACKOFF_WINDOW:?}",
                health.consecutive_failures,
            );
        }
    }
}

/// The two fields [`AudioMeter`] carries for this module — declared here so the
/// struct definition and its field list stay next to the behaviour that owns
/// them, the same split [`super::reservation`] and [`super::demotion`] use for
/// their own state.
pub(super) type Quarantine<S> = Vec<Quarantined<S>>;
pub(super) type ReleaseHealth = BTreeMap<String, TargetHealth>;
