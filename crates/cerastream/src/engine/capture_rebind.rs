//! Mid-stream capture-leg rebind (Todo 35, L6): the run-loop tick that reconciles
//! the live session's capture legs against the hotplug `DeviceRegistry` — tearing
//! down a leg whose device vanished and re-splicing a degraded device that
//! returned, under bounded slow-lane retries. It reuses the SAME device-monitor
//! stream `list-devices` and the audio meter consume; there is no parallel
//! hotplug mechanism. `docs/notes/capture-leg-resilience.md` records the policy.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use cerastream_core::graph::properties::CheckedPropertyExt;
use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_core::sources::{stable_identity, DiscoveredDevice};
use cerastream_ipc::error::{
    CaptureCause, CaptureCauseEntry, EngineError, ProcessErrorCode, ProcessErrorSource,
};
use cerastream_ipc::events::Event;

use super::capture::{
    probe_capture_leg_spec, realize_capture_leg_into, CaptureLegBuild, CaptureLegTarget,
    RealizedCaptureLeg,
};
use super::capture_resilience::loss_policy::{
    plan_capture_loss, LossDisposition, LossTrigger, SessionShape,
};
use super::capture_resilience::recovery_lanes::{
    dedupe_rejoins, repromote_due, should_reset_on_added, RecoveryLane,
};
use super::capture_resilience::{
    capture_degraded_notice, capture_promoted_notice, capture_rejoined_notice,
    plan_capture_start_with_origin, plan_rejoins, reconcile_capture_legs, ActiveIntent,
    CaptureLegOutcome, CaptureStartPlan, LegReadiness, OwnedCaptureLegBuild, StartOrigin,
};
use super::devices::capture_video_devices;
use super::held_devices::{held_for, merge_held};
use super::{Engine, Leg, Session, SessionMode, STANDBY_LEG_ID};

/// The session shape [`plan_capture_loss`] needs to disposition a loss, derived
/// from live session state. Shared by all three loss triggers (bus error,
/// hotplug vanish, HDMI source change) so they can never disagree about which
/// session mode they are deciding for.
pub(super) fn session_shape(session: &Session) -> SessionShape {
    match session.mode {
        SessionMode::Composition => SessionShape::Composition {
            primary: session
                .composition
                .as_ref()
                .map(|c| c.primary_input_id.clone())
                .unwrap_or_default(),
            secondary: session
                .composition
                .as_ref()
                .map(|c| c.secondary_input_id.clone()),
            down: session.composition.as_ref().is_some_and(|c| c.is_down()),
        },
        SessionMode::Passthrough => SessionShape::Passthrough,
        SessionMode::Transcode => SessionShape::Switching,
    }
}

/// Post-splice bus-error attribution + degrade: the same reconciliation this tick
/// performs, driven by a leg's own GStreamer failure instead of a hotplug vanish.
pub(super) mod bus_error;
mod source_change;

/// The pre-flight probe bound at start (the full negotiation budget, matching the
/// audio `probe_alsa_open`); the mid-stream rebind uses a shorter bound so the
/// supervision-loop tick that probes a returned device stays responsive.
pub(super) const START_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const REBIND_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) enum ProbedCaptureLeg {
    Playable(RealizedCaptureLeg),
    Unavailable(CaptureCause),
}

/// The owned build context a capture-leg transcode session keeps so the rebind can
/// re-splice a returned device's leg with the same parameters the start used, plus
/// the per-device recovery lane that bounds the rebind loop.
pub(crate) struct CaptureRebindCtx {
    pub source_changes: BTreeMap<String, super::capture::hdmirx::node::SourceChanges>,
    pub builds: BTreeMap<String, OwnedCaptureLegBuild>,
    pub lanes: BTreeMap<String, RecoveryLane>,
    pub previous_present: BTreeSet<String>,
    pub last_self_release: BTreeMap<String, Instant>,
    pub committed_at: BTreeMap<String, Instant>,
    #[cfg(test)]
    pub test_clock: Option<std::sync::Arc<dyn Fn() -> Instant + Send + Sync>>,
    /// The operator's intended active source (Todo 36), distinct from the CURRENT
    /// active leg (a fallback after a degrade): the re-promotion target.
    pub operator_active: Option<ActiveIntent>,
    /// Reboot-stable identity per capture leg id, so a degraded id's remembered
    /// identity resolves a renumbered return.
    pub identities: BTreeMap<String, Option<String>>,
    /// The operator's OWN selection when it degraded at start, so the start
    /// notice can say the stream is holding rather than silently switching.
    pub degraded_selected: Option<String>,
    pub capture_causes: BTreeMap<String, CaptureCause>,
}

impl CaptureRebindCtx {
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(clock) = &self.test_clock {
            return clock();
        }
        Instant::now()
    }

    fn record_self_release(&mut self, id: &str) {
        let key = self
            .identities
            .get(id)
            .and_then(Clone::clone)
            .unwrap_or_else(|| id.to_string());
        self.last_self_release.insert(key, self.now());
    }

    fn observe_present(&mut self, registry: &[DiscoveredDevice], now: Instant) {
        let present: BTreeSet<String> = registry
            .iter()
            .map(|device| stable_identity(device).unwrap_or_else(|| device.id.clone()))
            .collect();
        for added in present.difference(&self.previous_present) {
            if should_reset_on_added(now, self.last_self_release.get(added).copied()) {
                for (id, identity) in &self.identities {
                    if identity.as_deref().unwrap_or(id) == added {
                        self.lanes.entry(id.clone()).or_default().reset();
                    }
                }
            }
        }
        self.previous_present = present;
    }

    #[cfg(test)]
    /// A minimal context carrying only the start-policy record, for tests that
    /// drive the start notices on a fake session.
    pub(crate) fn fake_degraded_selected(id: &str) -> Self {
        let mut capture_causes = BTreeMap::new();
        capture_causes.insert(id.to_string(), CaptureCause::NoSignal);
        Self {
            source_changes: BTreeMap::new(),
            builds: BTreeMap::new(),
            lanes: BTreeMap::new(),
            previous_present: BTreeSet::new(),
            last_self_release: BTreeMap::new(),
            committed_at: BTreeMap::new(),
            test_clock: None,
            operator_active: None,
            identities: BTreeMap::new(),
            degraded_selected: Some(id.to_string()),
            capture_causes,
        }
    }
}

impl Session {
    /// Drop one live capture leg out of the program and record it degraded — the
    /// SINGLE path into [`Self::degraded_inputs`], shared by the hotplug-vanish
    /// teardown below and the post-splice bus-error degrade
    /// (`engine::capture_bus_error`). Recording the id is what hands the leg to
    /// `plan_rejoins`, so a leg that skips this is unrecoverable for the session.
    /// Idempotent: a leg both reconcilers reach is recorded once.
    pub(super) fn degrade_capture_leg(&mut self, id: &str) {
        self.teardown_capture_leg(id);
        if !self.degraded_inputs.iter().any(|d| d == id) {
            self.degraded_inputs.push(id.to_string());
        }
    }

    /// The `LossDisposition::EnterStandby` handler (Todo 7): the last real
    /// capture input is lost, by any trigger. `id` degrades exactly like any
    /// other lost leg — it lands in `degraded_inputs` and stays REJOINABLE, the
    /// existing rejoin machinery is what brings it back — but the program keeps
    /// producing by falling over to the passive [`STANDBY_LEG_ID`] leg instead of
    /// going dark, and the bitrate floor clamps down so the SRT stream survives
    /// on a non-zero feed. Publishes exactly ONE notice, reusing the existing
    /// `capture_video_error` code.
    pub(super) fn enter_standby(&mut self, id: &str, cause: Option<CaptureCause>) -> Event {
        self.degrade_capture_leg(id);
        self.set_active_leg(STANDBY_LEG_ID);
        self.standby_since = Some(std::time::SystemTime::now());
        if let Some(cause) = cause {
            if let Some(ctx) = self.rebind.as_mut() {
                ctx.capture_causes.insert(id.to_string(), cause);
            }
        }
        self.enter_standby_bitrate_floor();
        Event::Error {
            seq: 0,
            code: ProcessErrorCode::CaptureVideoError,
            source: ProcessErrorSource::Engine,
            reason: Some(
                "all capture inputs unavailable; streaming standby until a camera returns"
                    .to_string(),
            ),
            selected: false,
            capture_cause: cause,
        }
    }

    /// Record a composition fault — the compositor refused a frame, or its
    /// PRIMARY leg failed — as ONE event against the input that actually broke.
    ///
    /// Degrading the primary is what makes recovery possible at all:
    /// [`Self::degraded_inputs`] is the only input to `plan_rejoins`, and an
    /// onboard HDMI-RX never leaves the device registry (losing cable signal is
    /// not a device-vanish event), so nothing else in this tick could ever see it
    /// as torn down. Surfacing the error instead left it in exactly the untracked
    /// limbo this module exists to abolish.
    ///
    /// A genuine compositor-origin refusal still latches down so its flushed
    /// secondary pad is rebuilt on rejoin. A primary-leg bus error takes this
    /// path only in a graph without the floor; a floor-bearing graph records the
    /// primary failure through [`Self::fault_composition_floor`] instead.
    fn fault_composition(&mut self, reason: &str) -> Option<Event> {
        let primary = self.composition.as_mut().map(|composition| {
            composition.mark_down();
            composition.primary_input_id.clone()
        })?;
        self.degrade_capture_leg(&primary);
        Some(capture_degraded_notice(
            &primary,
            &format!("composition primary lost: {reason}"),
            None,
        ))
    }

    /// Floor-aware sibling of [`Self::fault_composition`], used by hotplug
    /// vanish and by an attributed primary-leg bus error when the floor is
    /// installed. Once the known-lost primary has been retired, the floor's
    /// `fallbackswitch` is set to manual and explicitly selects its linked black
    /// pad. `auto-switch=true` can retain a released active pad until its timeout,
    /// and it ignores writes to `active-pad` while enabled. This records the floor as
    /// ACTIVE rather than latching [`CompositionSession::mark_down`]: the
    /// secondary rebuild [`Self::resume_composition`] performs for a genuine
    /// compositor refusal exists to clear a GstAggregator flush the floor's
    /// presence prevents for THIS trigger, so it must take the floor's own,
    /// separate branch there instead.
    fn fault_composition_floor(&mut self, reason: &str) -> Option<Event> {
        let primary = self.composition.as_mut().map(|composition| {
            composition.mark_floor_active(Instant::now());
            composition.primary_input_id.clone()
        })?;
        self.degrade_capture_leg(&primary);
        if let Err(error) = self.select_composition_black_floor(&primary) {
            eprintln!("composition primary lost: black floor selection failed: {error}");
        }
        Some(capture_degraded_notice(
            &primary,
            &format!("composition primary lost: {reason}"),
            None,
        ))
    }

    fn select_composition_black_floor(&self, primary: &str) -> Result<(), EngineError> {
        let floor = match self.capture_targets.get(primary) {
            Some(CaptureLegTarget::Switch(floor)) => floor,
            _ => return Err(EngineError::Internal("composition floor is missing".into())),
        };
        let black_pad = floor
            .sink_pads()
            .into_iter()
            .find(|pad| pad.peer().is_some())
            .ok_or_else(|| EngineError::Internal("composition black pad is missing".into()))?;
        floor
            .set_property_checked("auto-switch", false)
            .map_err(|error| {
                EngineError::Internal(format!("hold composition black floor: {error}"))
            })?;
        floor
            .set_property_checked("active-pad", Some(&black_pad))
            .map_err(|error| {
                EngineError::Internal(format!("select composition black pad: {error}"))
            })
    }

    /// The composition primary rejoined: clear whichever latch was active and,
    /// only on the compositor-actually-refused path, queue the secondary for
    /// rebuild.
    ///
    /// Todo 11 adds a FIRST branch and leaves the rest verbatim:
    ///
    /// - **The floor was active** (hotplug vanish or an attributed primary bus
    ///   error): the `fallbackswitch` moves back to the primary on its first
    ///   buffer by itself, and the compositor never flushed the secondary's
    ///   aggregator pad, so there is nothing to rebuild — clear the floor and
    ///   return.
    /// - **The compositor genuinely refused** (`is_down()`, preserved verbatim
    ///   from todo 7/8): its aggregator pad is still latched at
    ///   `NOT_NEGOTIATED` — only a freshly requested pad or a `STREAM_START`
    ///   clears one (gstaggregator.c:1965-1985) — and its own source task
    ///   already stopped on that flow return, so without a rebuild the
    ///   composition re-refuses the very next frame. It is degraded SILENTLY:
    ///   this is part of the primary's recovery, not an independent capture
    ///   failure.
    fn resume_composition(&mut self, rejoined: &str) {
        let Some(composition) = self.composition.as_mut() else {
            return;
        };
        if composition.primary_input_id != rejoined {
            return;
        }
        if composition.is_floor_active() {
            composition.mark_floor_inactive();
            if let Some(CaptureLegTarget::Switch(floor)) = self.capture_targets.get(rejoined) {
                if let Err(error) = floor.set_property_checked("auto-switch", true) {
                    eprintln!("composition primary returned: floor auto-switch failed: {error}");
                }
            }
            return;
        }
        if !composition.is_down() {
            return;
        }
        composition.mark_up();
        let secondary = composition.secondary_input_id.clone();
        if self.legs.iter().any(|leg| leg.id == secondary) {
            self.degrade_capture_leg(&secondary);
            if let Some(ctx) = self.rebind.as_mut() {
                ctx.lanes.entry(secondary).or_default().reset();
            }
        }
    }

    /// Tear one capture leg's source subtree down: unlink and release its
    /// `fallbackswitch` pad, bring its elements to NULL, drop them from the
    /// pipeline, and forget the leg. Best-effort — a vanished device's elements
    /// may already be in an error state.
    fn teardown_capture_leg(&mut self, id: &str) {
        let Some(pos) = self.legs.iter().position(|l| l.id == id) else {
            return;
        };
        let leg = self.legs.remove(pos);
        if let Some(peer) = leg.sink_pad.peer() {
            let _ = peer.unlink(&leg.sink_pad);
        }
        if let Some(target) = self.capture_targets.get(id) {
            target.release_pad(&leg.sink_pad);
        }
        for element in &leg.elements {
            let _ = element.set_state(gst::State::Null);
            let _ = self.pipeline.remove(element);
        }
        let _ = self.switch_engine.source_lost(id);
        if let Some(ctx) = self.rebind.as_mut() {
            ctx.record_self_release(id);
            ctx.committed_at.remove(id);
        }
    }
}

impl Engine {
    /// Probe one capture leg to PLAYING readiness and, when playable, splice it —
    /// the production probe-then-splice the degrade/rebind paths share. `Ok(None)`
    /// means signal-less (degrade), `Err` a build failure. Delegated to the test
    /// realizer when one is installed so the behavior runs without hardware.
    pub(super) fn realize_capture_leg_probed(
        &self,
        pipeline: &gst::Pipeline,
        target: &CaptureLegTarget,
        build: &CaptureLegBuild,
        device: &DiscoveredDevice,
        index: usize,
        timeout: Duration,
    ) -> Result<ProbedCaptureLeg, EngineError> {
        #[cfg(test)]
        let test_realizer = self.test_leg_realizer.lock().clone();
        #[cfg(test)]
        if let Some(realizer) = test_realizer {
            return realizer(pipeline, target.element(), &device.id, index).map(|leg| match leg {
                Some(leg) => ProbedCaptureLeg::Playable(leg),
                None => ProbedCaptureLeg::Unavailable(CaptureCause::NoSignal),
            });
        }
        let spec = match bus_error::named_capture_leg_spec(build, device) {
            Ok(spec) => spec,
            Err(super::capture::CaptureLegSpecError::Unavailable(cause)) => {
                return Ok(ProbedCaptureLeg::Unavailable(cause));
            }
            Err(super::capture::CaptureLegSpecError::Engine(error)) => return Err(error),
        };
        match probe_capture_leg_spec(&spec, timeout)? {
            LegReadiness::Unavailable(cause) => Ok(ProbedCaptureLeg::Unavailable(cause)),
            LegReadiness::Playable => realize_capture_leg_into(pipeline, target, &spec, index)
                .map(ProbedCaptureLeg::Playable),
        }
    }

    /// Probe and splice the discoverable capture legs, applying the degrade policy
    /// (Todo 35): playable legs are pushed onto `legs`; the signal-less ids are
    /// returned as the degraded set. A build failure of the explicitly-selected
    /// device stays fatal; when NO capture leg can play the typed
    /// `capture-source-unavailable` error is returned (only-source-missing).
    #[allow(
        clippy::too_many_arguments,
        reason = "origin extends the existing capture-splice seam without reshaping prior recovery paths"
    )]
    pub(crate) fn splice_capture_legs(
        &self,
        origin: StartOrigin,
        pipeline: &gst::Pipeline,
        switch: &gst::Element,
        build: &CaptureLegBuild,
        devices: &[DiscoveredDevice],
        legs: &mut Vec<Leg>,
        capture_targets: &mut BTreeMap<String, CaptureLegTarget>,
    ) -> Result<Vec<CaptureCauseEntry>, EngineError> {
        let mut outcomes: Vec<CaptureLegOutcome> = Vec::new();
        let target = CaptureLegTarget::Switch(switch.clone());
        for device in devices {
            capture_targets.insert(device.id.clone(), target.clone());
            let (overrides, source_mode) = build.per_device(device);
            let device_build = CaptureLegBuild {
                overrides: &overrides,
                ..*build
            };
            match self.realize_capture_leg_probed(
                pipeline,
                &target,
                &device_build,
                device,
                legs.len(),
                START_PROBE_TIMEOUT,
            ) {
                Ok(ProbedCaptureLeg::Playable(realized)) => {
                    legs.push(Leg {
                        id: device.id.clone(),
                        sink_pad: realized.sink_pad,
                        elements: realized.elements,
                        is_capture: true,
                        held_device: held_for(&device_build, device),
                        source_mode,
                    });
                    outcomes.push(CaptureLegOutcome::playable(device.id.clone()));
                }
                Ok(ProbedCaptureLeg::Unavailable(cause)) => outcomes.push(match cause {
                    CaptureCause::NoSignal => CaptureLegOutcome::signal_less(device.id.clone()),
                    CaptureCause::NegotiationFailed
                    | CaptureCause::DeviceBusy
                    | CaptureCause::NoSiliconConverter
                    | CaptureCause::CompositionUnsupported
                    | CaptureCause::SecondaryUnavailable
                    | CaptureCause::DecoderUnavailable
                    | CaptureCause::UnsupportedFormat
                    | CaptureCause::InterlacedUnsupported
                    | CaptureCause::SourceChanged
                    | CaptureCause::SoftwarePixelPathRejected => {
                        CaptureLegOutcome::unavailable(device.id.clone(), cause)
                    }
                }),
                Err(e) if build.selected == Some(device.id.as_str()) => return Err(e),
                Err(e) => eprintln!("capture device '{}' unavailable, skipping: {e}", device.id),
            }
        }
        if outcomes.is_empty() && origin == StartOrigin::Operator {
            return Err(EngineError::CaptureUnavailable {
                message: "capture-source-unavailable: no capture input reached PLAYING".to_string(),
                capture_causes: Vec::new(),
            });
        }
        match plan_capture_start_with_origin(origin, &outcomes) {
            CaptureStartPlan::Fatal { unavailable } => Err(EngineError::CaptureUnavailable {
                message: format!(
                    "capture-source-unavailable: no capture input reached PLAYING ({})",
                    unavailable
                        .iter()
                        .map(|entry| entry.device.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                capture_causes: unavailable,
            }),
            CaptureStartPlan::StandbyStart { unavailable } => Ok(unavailable),
            CaptureStartPlan::Degraded { degraded } => Ok(degraded),
            CaptureStartPlan::Proceed => Ok(Vec::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_leg_realizer(&self, realizer: std::sync::Arc<super::LegRealizer>) {
        *self.test_leg_realizer.lock() = Some(realizer);
    }

    pub(super) fn rebind_composition_secondary(
        &self,
        input_id: &str,
        alpha: Option<f64>,
    ) -> Result<(), EngineError> {
        let registry = capture_video_devices(&self.device_registry_guard());
        let device = registry
            .into_iter()
            .find(|device| device.id == input_id)
            .ok_or_else(|| super::composition::secondary_unavailable(input_id))?;
        let job = {
            let mut inner = self.inner.lock();
            let session = inner.session.as_mut().ok_or(EngineError::NotStreaming)?;
            let composition = session.composition.as_ref().ok_or_else(|| {
                EngineError::ParamsInvalid("composition is not active".to_string())
            })?;
            if composition.secondary_input_id == input_id {
                return Ok(());
            }
            let route_id = composition.secondary_input_id.clone();
            let build = session
                .rebind
                .as_ref()
                .and_then(|context| context.snapshot_build(&route_id))
                .ok_or_else(|| {
                    EngineError::Internal("composition secondary has no rebind route".to_string())
                })?
                .with_selected(input_id.to_string());
            let target = CaptureLegTarget::Compositor {
                element: composition.element.clone(),
                pad_index: super::composition::SECONDARY_PAD_INDEX,
                alpha,
            };
            session.degrade_capture_leg(&route_id);
            RebindJob {
                session_id: session.session_id.clone(),
                device,
                pipeline: session.pipeline.clone(),
                target,
                build,
                source_mode: None,
                route_id,
                index: super::composition::SECONDARY_PAD_INDEX as usize,
            }
        };

        let leg = match self.realize_rebind_job_result(&job)? {
            ProbedCaptureLeg::Playable(leg) => leg,
            ProbedCaptureLeg::Unavailable(cause) => {
                return Err(super::composition::secondary_capture_unavailable(
                    &job.device.id,
                    cause,
                ));
            }
        };
        for notice in self.commit_rebind_job(&job, Some(leg)) {
            self.publish(notice);
        }
        Ok(())
    }

    /// Reconcile the live session's capture legs against the hotplug registry:
    /// tear down a leg whose device vanished (degrade + fail over to the remaining
    /// legs / pattern fill) and re-splice a degraded device that returned and
    /// probes playable, paced by the per-device recovery lane. Idle/passthrough/
    /// test-pattern sessions (no rebind context) are a no-op. Driven from `run.rs`.
    ///
    /// The lock is held for the DECISIONS only. Each rejoin's probe waits up to
    /// [`REBIND_PROBE_TIMEOUT`] on real GStreamer negotiation, and the facade is
    /// built on short `inner` critical sections — `list-devices`, the watchdog
    /// health read and every IPC control take the same mutex — so probing under it
    /// let one returning device stall all of them, serially, once per rejoin. The
    /// probe and realize now run OUTSIDE it against a snapshot, and the result is
    /// committed only if the session that asked is still the live one.
    pub fn capture_rebind_tick(&self) {
        let registry: Vec<DiscoveredDevice> = capture_video_devices(&self.device_registry_guard());

        let (mut notices, work) = self.plan_rebind_tick(registry);
        for job in work {
            let outcome = self.realize_rebind_job(&job);
            notices.extend(self.commit_rebind_job(&job, outcome));
        }
        for notice in notices {
            self.publish(notice);
        }
    }

    /// The locked half of the tick: teardowns, the rejoin plan, and a SNAPSHOT of
    /// everything each rejoin's probe will need. Returns with the lock released.
    fn plan_rebind_tick(&self, registry: Vec<DiscoveredDevice>) -> (Vec<Event>, Vec<RebindJob>) {
        let mut notices: Vec<Event> = Vec::new();
        let mut work: Vec<RebindJob> = Vec::new();
        {
            let mut inner = self.inner.lock();
            if inner.change_in_flight {
                return (notices, work);
            }
            let Some(session) = inner.session.as_mut() else {
                return (notices, work);
            };
            if session.rebind.is_none() {
                return (notices, work);
            }
            let now = session
                .rebind
                .as_ref()
                .map(CaptureRebindCtx::now)
                .unwrap_or_else(Instant::now);
            notices.extend(session.reconcile_source_changes());

            if let Some(ctx) = session.rebind.as_mut() {
                ctx.observe_present(&registry, now);
            }

            // A libuvc-driven leg detaches the kernel driver, so its device is
            // absent from the v4l2 registry for as long as the leg holds it.
            // Counting it present is what stops this tick reading the engine's
            // OWN open as an unplug and tearing the leg down (see `held_devices`).
            let present = merge_held(registry, &session.held_devices());
            let present_ids: Vec<String> = present.iter().map(|d| d.id.clone()).collect();

            let live_capture: Vec<String> = session
                .legs
                .iter()
                .filter(|l| l.is_capture)
                .map(|l| l.id.clone())
                .collect();
            let actions = reconcile_capture_legs(&live_capture, &present_ids);

            // Todo 7: route every vanish through the SAME `plan_capture_loss`
            // bus-error and HDMI source-change already use, so all three
            // triggers agree on when the last real camera enters standby versus
            // an ordinary degrade. `live` is recomputed each iteration — an
            // earlier id's teardown in this same loop changes what "live" means
            // for the next one.
            let shape = session_shape(session);
            for id in &actions.teardown {
                let live = session.live_capture_ids();
                let disposition = plan_capture_loss(
                    LossTrigger::Vanished,
                    Some(id),
                    &shape,
                    &live,
                    &session.degraded_inputs,
                );
                if disposition == LossDisposition::EnterStandby {
                    notices.push(session.enter_standby(id, None));
                } else if disposition == LossDisposition::CompositionPrimaryLost {
                    if let Some(event) =
                        session.fault_composition_floor("device vanished mid-stream")
                    {
                        notices.push(event);
                    }
                } else {
                    session.degrade_capture_leg(id);
                    notices.push(capture_degraded_notice(
                        id,
                        "device vanished mid-stream",
                        None,
                    ));
                }
            }
            if session.mode != super::SessionMode::Composition
                && session.active != STANDBY_LEG_ID
                && actions.teardown.iter().any(|id| id == &session.active)
            {
                session.repoint_active_to_first_leg();
            }

            let present_identity: Vec<(String, Option<String>)> = present
                .iter()
                .map(|d| (d.id.clone(), stable_identity(d)))
                .collect();
            for device in &present {
                if session.maybe_promote_operator_active(device, now) {
                    notices.push(capture_promoted_notice(&device.id));
                    break;
                }
            }
            let rejoins = dedupe_rejoins(plan_rejoins(
                &session.degraded_inputs,
                &present_identity,
                |id| session.remembered_identity(id),
                |id| {
                    session
                        .rebind
                        .as_ref()
                        .is_none_or(|ctx| ctx.lanes.get(id).is_none_or(|lane| lane.probe_due(now)))
                },
            ));
            for rj in &rejoins {
                let Some(device) = present.iter().find(|d| d.id == rj.present_id) else {
                    continue;
                };
                if session.legs.iter().any(|leg| leg.id == device.id) {
                    continue;
                }
                let route_id = rj
                    .cleared_degraded_id
                    .as_deref()
                    .unwrap_or(rj.present_id.as_str());
                let Some(build) = session
                    .rebind
                    .as_ref()
                    .and_then(|context| context.snapshot_build(route_id))
                else {
                    continue;
                };
                let original = build.leg_build();
                let selected = (original.selected == Some(route_id))
                    .then_some(device.id.as_str())
                    .or(original.selected);
                let source_build = CaptureLegBuild {
                    selected,
                    ..original
                };
                let (overrides, source_mode) = source_build.per_device(device);
                let adjusted_build = CaptureLegBuild {
                    overrides: &overrides,
                    ..source_build
                };
                let build = OwnedCaptureLegBuild::from_build(&adjusted_build);
                let Some(target) = session.capture_targets.get(route_id).cloned() else {
                    continue;
                };
                work.push(RebindJob {
                    session_id: session.session_id.clone(),
                    device: device.clone(),
                    pipeline: session.pipeline.clone(),
                    target,
                    build,
                    source_mode,
                    route_id: route_id.to_string(),
                    index: session.legs.len() + work.len(),
                });
            }
        }
        (notices, work)
    }

    /// The UNLOCKED half: probe the returned device and, when it is playable,
    /// realize its leg. This is the part that waits on GStreamer.
    fn realize_rebind_job(&self, job: &RebindJob) -> Option<RealizedCaptureLeg> {
        match self.realize_rebind_job_result(job).ok()? {
            ProbedCaptureLeg::Playable(leg) => Some(leg),
            ProbedCaptureLeg::Unavailable(cause) => {
                let notice = {
                    let mut inner = self.inner.lock();
                    inner
                        .session
                        .as_mut()
                        .filter(|session| session.session_id == job.session_id)
                        .and_then(|session| session.rebind.as_mut())
                        .and_then(|ctx| {
                            let previous = ctx.capture_causes.insert(job.route_id.clone(), cause);
                            (previous != Some(cause)).then(|| {
                                capture_degraded_notice(
                                    &job.device.id,
                                    "capture renegotiation refused",
                                    Some(cause),
                                )
                            })
                        })
                };
                if let Some(notice) = notice {
                    self.publish(notice);
                }
                None
            }
        }
    }

    fn realize_rebind_job_result(&self, job: &RebindJob) -> Result<ProbedCaptureLeg, EngineError> {
        let outcome = self.realize_capture_leg_probed(
            &job.pipeline,
            &job.target,
            &job.build.leg_build(),
            &job.device,
            job.index,
            REBIND_PROBE_TIMEOUT,
        );
        {
            let mut inner = self.inner.lock();
            if let Some(ctx) = inner
                .session
                .as_mut()
                .filter(|session| session.session_id == job.session_id)
                .and_then(|session| session.rebind.as_mut())
            {
                ctx.record_self_release(&job.route_id);
            }
        }
        let outcome = outcome?;
        if let ProbedCaptureLeg::Playable(leg) = &outcome {
            for element in &leg.elements {
                let _ = element.sync_state_with_parent();
            }
        }
        Ok(outcome)
    }

    /// Reacquire the lock and commit — but only if the answer is still ABOUT the
    /// session that asked, and that session still wants this device back.
    ///
    /// Both conditions are real: a `stop` or a `change-config` can replace the
    /// session while the probe runs, and the bus-error degrade path can move the
    /// device meanwhile. A leg realized for a session that no longer exists is torn
    /// back out rather than spliced into whatever is live now.
    fn commit_rebind_job(&self, job: &RebindJob, leg: Option<RealizedCaptureLeg>) -> Vec<Event> {
        let mut notices = Vec::new();
        let mut inner = self.inner.lock();
        let stale = inner
            .session
            .as_ref()
            .is_none_or(|session| session.session_id != job.session_id);
        if stale {
            drop(inner);
            discard_realized_leg(&job.pipeline, &job.target, leg);
            return notices;
        }
        let Some(session) = inner.session.as_mut() else {
            return notices;
        };
        let Some(leg) = leg else {
            if let Some(ctx) = session.rebind.as_mut() {
                let now = ctx.now();
                ctx.lanes
                    .entry(job.route_id.clone())
                    .or_default()
                    .on_failed_probe(now);
            }
            return notices;
        };
        let attached = if session.switch_engine.state(&job.device.id).is_some() {
            session.switch_engine.source_reattached(&job.device.id)
        } else {
            session.switch_engine.add_source(&job.device.id)
        };
        // The playable probe authorizes pre-roll for known IDs as well as new ones.
        if let Err(error) = attached.and_then(|_| session.switch_engine.pre_rolled(&job.device.id))
        {
            eprintln!("capture rebind FSM refused '{}': {error}", job.device.id);
            if let Some(ctx) = session.rebind.as_mut() {
                let now = ctx.now();
                ctx.lanes
                    .entry(job.route_id.clone())
                    .or_default()
                    .on_failed_probe(now);
            }
            drop(inner);
            discard_realized_leg(&job.pipeline, &job.target, Some(leg));
            return notices;
        }
        session.legs.push(Leg {
            id: job.device.id.clone(),
            sink_pad: leg.sink_pad,
            elements: leg.elements,
            is_capture: true,
            held_device: held_for(&job.build.leg_build(), &job.device),
            source_mode: job.source_mode,
        });
        session
            .capture_targets
            .insert(job.device.id.clone(), job.target.clone());
        session.degraded_inputs.retain(|d| d != &job.device.id);
        session.degraded_inputs.retain(|d| d != &job.route_id);
        if let Some(ctx) = session.rebind.as_mut() {
            let now = ctx.now();
            ctx.committed_at.insert(job.device.id.clone(), now);
            if job.route_id == job.device.id {
                ctx.lanes.entry(job.device.id.clone()).or_default().reset();
                ctx.capture_causes.remove(&job.device.id);
                ctx.identities
                    .insert(job.device.id.clone(), stable_identity(&job.device));
            } else {
                ctx.replace_route(&job.route_id, &job.device, job.build.clone());
                session.capture_targets.remove(&job.route_id);
                // Legal only in this branch: a same-id return needs the `Lost`
                // entry teardown leaves behind, and this route has moved to a
                // different id.
                if let Err(error) = session.switch_engine.remove_source(&job.route_id) {
                    eprintln!(
                        "capture rebind kept '{}' in the switch engine: {error}",
                        job.route_id
                    );
                }
            }
        }
        session.resume_composition(&job.device.id);
        notices.push(capture_rejoined_notice(&job.device.id));
        // Standby exit is the ONE re-promotion case with no dwell (Todo 7): a
        // real camera returning while the program is on the passive standby leg
        // re-promotes IMMEDIATELY, unlike the general re-promotion dwell todo 8
        // adds elsewhere. Reuses the EXISTING promoted notice — never a second
        // notice type — naming whichever leg the ranked selector actually chose,
        // which need not be this rejoin's own device if a higher-ranked backup
        // also rejoined earlier this tick.
        if session.active == STANDBY_LEG_ID {
            session.standby_since = None;
            session.exit_standby_bitrate_floor();
            session.repoint_active_to_first_leg();
            if session.active != STANDBY_LEG_ID {
                let promoted = session.active.clone();
                notices.push(capture_promoted_notice(&promoted));
            }
        } else if session.maybe_promote_operator_active(
            &job.device,
            session
                .rebind
                .as_ref()
                .map(CaptureRebindCtx::now)
                .unwrap_or_else(Instant::now),
        ) {
            notices.push(capture_promoted_notice(&job.device.id));
        }
        notices
    }
}

/// One returned device's rebind, hoisted out of the engine mutex.
///
/// Everything the probe and the realize need is copied in, so the slow work
/// borrows nothing from `Inner`. `session_id` is the generation that makes the
/// commit checkable: it changes on every `start`, so an answer produced for a
/// session that has since been stopped or replaced is recognisably stale.
struct RebindJob {
    session_id: String,
    device: DiscoveredDevice,
    pipeline: gst::Pipeline,
    target: CaptureLegTarget,
    build: OwnedCaptureLegBuild,
    source_mode: Option<super::capture::source_mode::SourceMode>,
    route_id: String,
    index: usize,
}

/// Undo a leg realized for a session that is no longer live: back to NULL, its
/// switch pad released, out of the pipeline. Without this a stale probe would
/// leave orphaned elements running inside a graph nobody is reading.
fn discard_realized_leg(
    pipeline: &gst::Pipeline,
    target: &CaptureLegTarget,
    leg: Option<RealizedCaptureLeg>,
) {
    let Some(leg) = leg else {
        return;
    };
    if let Some(peer) = leg.sink_pad.peer() {
        let _ = peer.unlink(&leg.sink_pad);
    }
    target.release_pad(&leg.sink_pad);
    for element in &leg.elements {
        let _ = element.set_state(gst::State::Null);
        let _ = pipeline.remove(element);
    }
}

impl Session {
    /// Prefer a ranked capture input; fall over to the passive standby leg when
    /// none remains (Todo 7 closes the gap todo 6 deliberately left open — before
    /// standby existed this second tier was `legs.first()`, i.e. synthetic `a`).
    pub(super) fn repoint_active_to_first_leg(&mut self) {
        let Some(first) = self.select_failover_leg().or_else(|| {
            self.legs
                .iter()
                .any(|leg| leg.id == STANDBY_LEG_ID)
                .then(|| STANDBY_LEG_ID.to_string())
        }) else {
            return;
        };
        self.set_active_leg(&first);
    }

    /// The single active-pad actuator both the degrade fail-over and the
    /// operator-source re-promotion route through.
    fn set_active_leg(&mut self, id: &str) -> bool {
        let pad = self.leg_pad(id).cloned();
        let (Some(switch), Some(pad)) = (&self.switch, pad) else {
            return false;
        };
        let mut next_switch = self.switch_engine.clone();
        if let Err(error) = next_switch.switch_to(id) {
            eprintln!("capture automatic switch refused '{id}': {error}");
            return false;
        }
        if let Err(error) = switch.set_property_checked("active-pad", &pad) {
            eprintln!("capture automatic switch refused '{id}': {error}");
            return false;
        }
        self.switch_engine = next_switch;
        self.active = id.to_string();
        self.automatic_failover = Some(super::rate_adapt::AutomaticFailover {
            input_id: id.to_string(),
            since: Instant::now(),
        });
        true
    }

    /// Record an operator `switch-input` as the new intended active source (a
    /// non-capture target clears it), so a later return of the previous device does
    /// NOT clobber the operator's choice.
    pub(crate) fn note_operator_switch(&mut self, input_id: &str) {
        if let Some(ctx) = self.rebind.as_mut() {
            ctx.operator_active = ctx.identities.get(input_id).map(|stable_id| ActiveIntent {
                id: input_id.to_string(),
                stable_id: stable_id.clone(),
            });
        }
    }

    /// Re-promote a rejoined `device` to active when it is the operator's intended
    /// source (matched by stable identity); no-op if already active or switched away.
    fn maybe_promote_operator_active(&mut self, device: &DiscoveredDevice, now: Instant) -> bool {
        let Some(intent) = self.rebind.as_ref().and_then(|c| c.operator_active.clone()) else {
            return false;
        };
        let sid = stable_identity(device);
        if self.active == device.id || !intent.matches(&device.id, sid.as_deref()) {
            return false;
        }
        if !self
            .rebind
            .as_ref()
            .and_then(|ctx| ctx.committed_at.get(&device.id))
            .is_some_and(|committed| repromote_due(*committed, now))
        {
            return false;
        }
        if !self.set_active_leg(&device.id) {
            return false;
        }
        if let Some(ctx) = self.rebind.as_mut() {
            ctx.operator_active = Some(ActiveIntent {
                id: device.id.clone(),
                stable_id: sid,
            });
        }
        true
    }

    /// A degraded leg id's remembered reboot-stable identity (for renumber matching).
    fn remembered_identity(&self, id: &str) -> Option<String> {
        self.rebind
            .as_ref()
            .and_then(|c| c.identities.get(id).cloned())
            .flatten()
    }
}
