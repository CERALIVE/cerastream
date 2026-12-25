//! Mid-stream capture-leg rebind (Todo 35, L6): the run-loop tick that reconciles
//! the live session's capture legs against the hotplug `DeviceRegistry` — tearing
//! down a leg whose device vanished and re-splicing a degraded device that
//! returned, under bounded slow-lane retries. It reuses the SAME device-monitor
//! stream `list-devices` and the audio meter consume; there is no parallel
//! hotplug mechanism. `docs/notes/capture-leg-resilience.md` records the policy.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_core::sources::usb_attachment::UsbAttachment;
use cerastream_core::sources::{stable_identity, DiscoveredDevice};
use cerastream_ipc::error::{
    CaptureCause, CaptureCauseEntry, EngineError, ProcessErrorCode, ProcessErrorSource,
};
use cerastream_ipc::events::Event;

use super::authority::CutIn;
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
use super::composition::{op, JobCustody};
use super::devices::capture_video_devices;
use super::held_devices::{
    attachment_moved, held_for, leg_input_kind, merge_held, moved_leg, moved_route,
    releases_v4l2_node, Opener, Reopening, StillHere,
};
use super::mic_routes::CaptureRelease;
use super::output_size::measure::{InputSlot, SLICE};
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

/// A Start none of whose cameras reached PLAYING, each with its reason.
pub(super) fn none_reached_playing(unavailable: Vec<CaptureCauseEntry>) -> EngineError {
    let devices: Vec<&str> = unavailable
        .iter()
        .map(|entry| entry.device.as_str())
        .collect();
    EngineError::CaptureUnavailable {
        message: format!(
            "capture-source-unavailable: no capture input reached PLAYING ({})",
            devices.join(", ")
        ),
        capture_causes: unavailable,
    }
}

/// Post-splice bus-error attribution + degrade: the same reconciliation this tick
/// performs, driven by a leg's own GStreamer failure instead of a hotplug vanish.
pub(super) mod bus_error;
pub(super) mod source_change;

/// The pre-flight probe bound at start (the full negotiation budget, matching the
/// audio `probe_alsa_open`); the mid-stream rebind uses a shorter bound so the
/// supervision-loop tick that probes a returned device stays responsive.
pub(super) const START_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
pub(super) enum CaptureProbe<'a> {
    Start(Option<&'a CaptureRelease>),
    PickedStart(Option<&'a CaptureRelease>),
    /// The camera a live size change puts on air.
    Resize(Option<&'a CaptureRelease>),
    /// A rejoin: every native step is admitted afresh on the job's graph, and none once a
    /// pick wants the slot.
    Rebind(&'a JobCustody, &'a InputSlot),
}

/// Test seam: the capture spec a rejoin on this pipeline realizes instead of
/// the device's own, so the production probe and splice run on the host.
#[cfg(test)]
pub(super) static REJOIN_SPEC: parking_lot::Mutex<
    Vec<(gst::Pipeline, cerastream_core::graph::GraphSpec)>,
> = parking_lot::Mutex::new(Vec::new());

mod edits;
mod removal;
pub(super) use removal::{close_off_air, idle, Removals};
mod rejoin;
mod secondary;
pub(in crate::engine) use edits::CameraEdits;
use rejoin::RebindJob;
pub(in crate::engine) use secondary::PreparedSecondary;
#[cfg(test)]
pub(super) use secondary::PUSH_HELD;
const REBIND_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) enum ProbedCaptureLeg {
    Playable(RealizedCaptureLeg),
    Unavailable(CaptureCause),
}

pub(super) struct SplicedCapture {
    pub causes: Vec<CaptureCauseEntry>,
    pub codecs: BTreeMap<String, String>,
}

/// One resolution for the leg's codec and the device it holds. No selector
/// lookup on a switch, when discovery may no longer list this camera.
fn track_camera(
    codecs: &mut BTreeMap<String, String>,
    build: &CaptureLegBuild,
    device: &DiscoveredDevice,
) -> Option<Box<DiscoveredDevice>> {
    let kind = leg_input_kind(build, device).ok()?;
    if let Some(token) = super::capture::capture_input_codec_token(&kind) {
        codecs.insert(device.id.clone(), token);
    }
    releases_v4l2_node(&kind).then(|| Box::new(device.clone()))
}

/// The owned build context a capture-leg transcode session keeps so the rebind can
/// re-splice a returned device's leg with the same parameters the start used, plus
/// the per-device recovery lane that bounds the rebind loop.
pub(crate) struct CaptureRebindCtx {
    pub source_changes:
        BTreeMap<String, std::sync::Arc<super::capture::hdmirx::node::SourceChanges>>,
    pub builds: BTreeMap<String, OwnedCaptureLegBuild>,
    /// Compressed inputs only. Raw cameras and black standby have no input codec.
    pub codecs: BTreeMap<String, String>,
    pub lanes: BTreeMap<String, RecoveryLane>,
    pub previous_present: BTreeSet<String>,
    pub last_self_release: BTreeMap<String, Instant>,
    /// The last time a rejoin or a live swap opened each USB unit, or a swap closed it. Not
    /// by route: twins report one serial, so one route can try both, and a renumbered camera
    /// changes its route.
    pub reopening: BTreeMap<UsbAttachment, Reopening>,
    pub committed_at: BTreeMap<String, Instant>,
    #[cfg(test)]
    pub test_clock: Option<std::sync::Arc<dyn Fn() -> Instant + Send + Sync>>,
    /// The operator's intended active source (Todo 36), distinct from the CURRENT
    /// active leg (a fallback after a degrade): the re-promotion target.
    pub operator_active: Option<ActiveIntent>,
    /// Reboot-stable identity per capture leg id, so a degraded id's remembered
    /// identity resolves a renumbered return.
    pub identities: BTreeMap<String, Option<String>>,
    /// The camera each route had last, to tell it from another one that has its number
    /// ([`Engine::without_takers`], [`Engine::returning_cameras`]).
    pub known: BTreeMap<String, DiscoveredDevice>,
    // Unlike `cameras`, which activation consumes, these keys live as long
    // as the attached legs and include the serial and physical group.
    pub capture_keys: BTreeMap<String, Option<String>>,
    /// The operator's OWN selection when it degraded at start, so the start
    /// notice can say the stream is holding rather than silently switching.
    pub degraded_selected: Option<String>,
    pub capture_causes: BTreeMap<String, CaptureCause>,
    /// The launch's cameras as one refusal pass lists them: those it probes, in
    /// discovery order, then the one it knows is lost. Only for the launch's last check
    /// ([`Session::refuse_moved_cameras`]), which takes them; a composition, which never
    /// reselects, carries none.
    pub cameras: Vec<DiscoveredDevice>,
}

impl CaptureRebindCtx {
    pub(super) fn now(&self) -> Instant {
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
            codecs: BTreeMap::new(),
            lanes: BTreeMap::new(),
            previous_present: BTreeSet::new(),
            last_self_release: BTreeMap::new(),
            reopening: BTreeMap::new(),
            committed_at: BTreeMap::new(),
            test_clock: None,
            operator_active: None,
            identities: BTreeMap::new(),
            known: BTreeMap::new(),
            capture_keys: BTreeMap::new(),
            degraded_selected: Some(id.to_string()),
            capture_causes,
            cameras: Vec::new(),
        }
    }
}

impl Session {
    /// Drop one live capture leg out of the program and record it degraded — the
    /// SINGLE path a LIVE loss takes into [`Self::degraded_inputs`], shared by the
    /// hotplug-vanish teardown below and the post-splice bus-error degrade
    /// (`engine::capture_bus_error`). Recording the id is what hands the leg to
    /// `plan_rejoins`, so a leg that skips this is unrecoverable for the session.
    /// Idempotent: a leg both reconcilers reach is recorded once. A launch's own
    /// refusals are recorded by the build and [`Self::refuse_moved_cameras`], in one
    /// order; live losses keep the order they happen in.
    pub(in crate::engine) fn plan_degrade(&mut self, id: &str, edits: &mut CameraEdits) {
        edits.remove(self, id, true);
        if !self.degraded_inputs.iter().any(|d| d == id) {
            self.degraded_inputs.push(id.to_string());
        }
    }

    #[cfg(test)]
    pub(super) fn degrade_capture_leg(&mut self, id: &str) {
        let mut edits = CameraEdits::default();
        self.plan_degrade(id, &mut edits);
        edits.run(None, None);
    }

    /// The `LossDisposition::EnterStandby` handler (Todo 7): the last real
    /// capture input is lost, by any trigger. `id` degrades exactly like any
    /// other lost leg — it lands in `degraded_inputs` and stays REJOINABLE, the
    /// existing rejoin machinery is what brings it back — but the program keeps
    /// producing by falling over to the passive [`STANDBY_LEG_ID`] leg instead of
    /// going dark, and the bitrate floor clamps down so the SRT stream survives
    /// on a non-zero feed. Publishes exactly ONE notice, reusing the existing
    /// `capture_video_error` code.
    pub(super) fn plan_standby(
        &mut self,
        id: &str,
        cause: Option<CaptureCause>,
        edits: &mut CameraEdits,
    ) -> Event {
        self.plan_degrade(id, edits);
        self.set_active_leg(STANDBY_LEG_ID, edits);
        if let Some(cause) = cause {
            if let Some(ctx) = self.rebind.as_mut() {
                ctx.capture_causes.insert(id.to_string(), cause);
            }
        }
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

    #[cfg(test)]
    pub(super) fn enter_standby(&mut self, id: &str, cause: Option<CaptureCause>) -> Event {
        let mut edits = CameraEdits::default();
        let notice = self.plan_standby(id, cause, &mut edits);
        edits.run(None, None);
        notice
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
    /// This is the ONLY primary-loss handler: both a genuine compositor-origin
    /// refusal and an attributed primary-leg bus error/vanish take this path
    /// and latch [`CompositionSession::mark_down`], so [`Self::resume_composition`]
    /// always rebuilds the flushed secondary pad on rejoin. Composition
    /// primary-loss continuity beyond this raw latch (a black in-graph floor,
    /// or an internal suspend to the secondary alone) is
    /// `engine/composition_suspend.rs`'s job, keyed off `mark_down`'s
    /// timestamp — see that module's doc comment.
    fn fault_composition(&mut self, reason: &str, edits: &mut CameraEdits) -> Option<Event> {
        let primary = self.composition.as_mut().map(|composition| {
            composition.mark_down();
            composition.primary_input_id.clone()
        })?;
        self.plan_degrade(&primary, edits);
        Some(capture_degraded_notice(
            &primary,
            &format!("composition primary lost: {reason}"),
            None,
        ))
    }

    /// The composition primary, known as `route_id`, rejoined: clear the latch and queue the
    /// secondary for rebuild.
    ///
    /// The secondary is rebuilt even though it never failed. Its aggregator pad is
    /// still latched at `NOT_NEGOTIATED` — only a freshly requested pad or a
    /// `STREAM_START` clears one (gstaggregator.c:1965-1985) — and its own source
    /// task already stopped on that flow return, so without a rebuild the
    /// composition re-refuses the very next frame. It is degraded SILENTLY: this
    /// is part of the primary's recovery, not an independent capture failure.
    fn resume_composition(&mut self, route_id: &str, edits: &mut CameraEdits) {
        let secondary = match self.composition.as_mut() {
            Some(composition)
                if composition.is_down() && composition.primary_input_id == route_id =>
            {
                composition.mark_up();
                composition.secondary_input_id.clone()
            }
            _ => return,
        };
        if self.legs.iter().any(|leg| leg.id == secondary) {
            self.plan_degrade(&secondary, edits);
            if let Some(ctx) = self.rebind.as_mut() {
                ctx.lanes.entry(secondary).or_default().reset();
            }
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
        probe: CaptureProbe<'_>,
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
        let rejoin = match probe {
            CaptureProbe::Rebind(job, _) => Some(job),
            CaptureProbe::Start(_) | CaptureProbe::PickedStart(_) | CaptureProbe::Resize(_) => None,
        };
        let prepare = rejoin
            .map(|job| job.next::<op::Prepare>("rejoin-prepare"))
            .transpose()?;
        // Each native entry reads the fence first: on RK3588 the spec already
        // reads an HDMI receiver.
        if let Some(cause) = self.refuse_open(device, rejoin.is_some())? {
            return Ok(ProbedCaptureLeg::Unavailable(cause));
        }
        #[cfg(test)]
        let seam = REJOIN_SPEC
            .lock()
            .iter()
            .find(|(at, _)| at == pipeline)
            .map(|(_, spec)| spec.clone());
        #[cfg(not(test))]
        let seam = None;
        let spec = match seam.map_or_else(|| bus_error::named_capture_leg_spec(build, device), Ok) {
            Ok(spec) => spec,
            Err(super::capture::CaptureLegSpecError::Unavailable(cause)) => {
                return Ok(ProbedCaptureLeg::Unavailable(cause));
            }
            Err(super::capture::CaptureLegSpecError::Engine(error)) => return Err(error),
        };
        drop(prepare);
        let owner = match probe {
            CaptureProbe::Start(owner)
            | CaptureProbe::PickedStart(owner)
            | CaptureProbe::Resize(owner) => owner,
            CaptureProbe::Rebind(..) => Some(self.kept_capture.as_ref()),
        };
        if let Some(owner) = owner {
            owner.admit()?;
        }
        let picked = || matches!(probe, CaptureProbe::Rebind(_, inputs) if inputs.picked());
        if self.inner.lock().operator_stop_matched() || picked() {
            return Err(EngineError::StartCancelled);
        }
        let probing = rejoin
            .map(|job| job.next::<op::Probe>("rejoin-probe"))
            .transpose()?;
        let refused = || {
            self.refuse_open(device, rejoin.is_some())
                .map(|cause| cause.or_else(|| moved_route(&spec, device)))
        };
        if let Some(cause) = refused()? {
            return Ok(ProbedCaptureLeg::Unavailable(cause));
        }
        let readiness = match probe {
            CaptureProbe::Start(_) | CaptureProbe::PickedStart(_) | CaptureProbe::Resize(_) => {
                let cancelled = || {
                    let inner = self.inner.lock();
                    inner.operator_stop_matched()
                        || inner
                            .rebuild_cancel
                            .as_ref()
                            .is_some_and(|(token, _)| token.check().is_err())
                        || inner.attempt_owner.as_ref().is_some_and(|attempt| {
                            attempt.cancelled.load(std::sync::atomic::Ordering::Acquire)
                        })
                };
                let limit = || {
                    owner.map_or_else(
                        || Instant::now() + START_PROBE_TIMEOUT,
                        |owner| owner.deadline(START_PROBE_TIMEOUT),
                    )
                };
                let check = |deadline, give_up| {
                    super::capture::probe_start_leg(&spec, owner, &cancelled, deadline, give_up)
                };
                let deadline = limit();
                let first = check(deadline, None)?;
                let timed_out = Instant::now() >= deadline;
                // Reuse its exact route only after the first close was confirmed.
                let again = match (probe, first) {
                    // A newly attached USB camera can fail negotiation on its first open.
                    (
                        CaptureProbe::PickedStart(_),
                        LegReadiness::Unavailable(CaptureCause::NegotiationFailed),
                    ) if !timed_out
                        && spec
                            .elements
                            .iter()
                            .any(|e| e.factory == cerastream_core::sources::UVC_SOURCE_FACTORY) =>
                    {
                        Some((deadline, None))
                    }
                    // Now and then a USB camera opens and never sends a picture.
                    (
                        CaptureProbe::Resize(_),
                        LegReadiness::Unavailable(CaptureCause::NoSignal),
                    ) if timed_out => {
                        let give_up = self.stopped_or_unplugged(device);
                        (!give_up()).then(|| (limit(), Some(give_up)))
                    }
                    _ => None,
                };
                if let Some((deadline, give_up)) = again {
                    if let Some(cause) = refused()? {
                        return Ok(ProbedCaptureLeg::Unavailable(cause));
                    }
                    let second = check(deadline, give_up)?;
                    if cancelled() {
                        return Err(EngineError::StartCancelled);
                    }
                    second
                } else {
                    first
                }
            }
            CaptureProbe::Rebind(_, inputs) => {
                let inputs = inputs.clone();
                let give_up = Box::new(move || inputs.picked());
                probe_capture_leg_spec(&spec, REBIND_PROBE_TIMEOUT, owner, Some(give_up))?
            }
        };
        drop(probing);
        if picked() {
            return Err(EngineError::StartCancelled);
        }
        match readiness {
            LegReadiness::Unavailable(cause) => Ok(ProbedCaptureLeg::Unavailable(cause)),
            LegReadiness::Playable => {
                if let Some(owner) = owner {
                    owner.admit()?;
                }
                if self.inner.lock().operator_stop_matched() {
                    return Err(EngineError::StartCancelled);
                }
                let _attach = rejoin
                    .map(|job| job.next::<op::Attach>("rejoin-attach"))
                    .transpose()?;
                let leg = realize_capture_leg_into(pipeline, target, &spec, index)?;
                if let Some(graph) =
                    super::launch_watch::watch(pipeline).filter(|_| rejoin.is_none())
                {
                    let node = super::play_state::NodeCamera::of(device, &leg.elements);
                    graph.nodes.lock().extend(node);
                }
                Ok(ProbedCaptureLeg::Playable(leg))
            }
        }
    }

    /// Whether a second try of `device` is pointless by now: a Stop waits for the stream, or
    /// the camera's USB unit left its port.
    fn stopped_or_unplugged(&self, device: &DiscoveredDevice) -> super::capture::GiveUp {
        let stream = self.inner.lock().held_record().cloned();
        let camera = device.clone();
        Box::new(move || {
            stream
                .as_ref()
                .is_some_and(|stream| stream.cause().is_some())
                || attachment_moved(&camera)
        })
    }

    /// Probe and splice the discoverable capture legs, applying the degrade policy
    /// (Todo 35): playable legs are pushed onto `legs`; the signal-less ids are
    /// returned as the degraded set. A build failure of the `picked` device stays
    /// fatal, even when a pad switch left another camera owning the capture preset
    /// (`build.selected`); when NO capture leg can play the typed
    /// `capture-source-unavailable` error is returned (only-source-missing).
    #[allow(
        clippy::too_many_arguments,
        reason = "origin extends the existing capture-splice seam without reshaping prior recovery paths"
    )]
    pub(super) fn splice_capture_legs(
        &self,
        origin: StartOrigin,
        pipeline: &gst::Pipeline,
        switch: &gst::Element,
        build: &CaptureLegBuild,
        picked: Option<&str>,
        requested: Option<&str>,
        devices: &[DiscoveredDevice],
        legs: &mut Vec<Leg>,
        capture_targets: &mut BTreeMap<String, CaptureLegTarget>,
        owner: Option<&CaptureRelease>,
    ) -> Result<SplicedCapture, EngineError> {
        let mut codecs = BTreeMap::new();
        let mut outcomes: Vec<CaptureLegOutcome> = Vec::new();
        let target = CaptureLegTarget::Switch(switch.clone());
        let (launching, resizing) = {
            let inner = self.inner.lock();
            (inner.launching(), inner.resizing())
        };
        for device in devices {
            capture_targets.insert(device.id.clone(), target.clone());
            let (overrides, source_mode) = build.per_device(device);
            let device_build = CaptureLegBuild {
                overrides: &overrides,
                ..*build
            };
            let id = Some(device.id.as_str());
            let probe = if device.usb_attachment.is_none() {
                CaptureProbe::Start(owner)
            } else if requested == id && launching {
                CaptureProbe::PickedStart(owner)
            } else if picked == id && resizing {
                CaptureProbe::Resize(owner)
            } else {
                CaptureProbe::Start(owner)
            };
            let probed = self.realize_capture_leg_probed(
                pipeline,
                &target,
                &device_build,
                device,
                legs.len(),
                probe,
            );
            if matches!(probed, Err(EngineError::StartCancelled)) {
                return Err(EngineError::StartCancelled);
            }
            if let Some(owner) = owner {
                if owner
                    .build_deadline()
                    .is_some_and(|end| Instant::now() >= end)
                {
                    return Err(super::change_policy::build_timeout());
                }
                if !owner.can_open() {
                    return Err(EngineError::Internal(
                        "guarded video probe release unconfirmed".into(),
                    ));
                }
            }
            match probed {
                Ok(ProbedCaptureLeg::Playable(realized)) => {
                    legs.push(Leg {
                        id: device.id.clone(),
                        sink_pad: realized.sink_pad,
                        elements: realized.elements,
                        is_capture: true,
                        held_device: track_camera(&mut codecs, &device_build, device),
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
                Err(e) if picked == Some(device.id.as_str()) => return Err(e),
                Err(EngineError::Internal(detail)) => {
                    cerastream_core::jlog!(
                        Error,
                        "capture device '{}' failed to start, keeping for rejoin: {detail}",
                        device.id
                    );
                    outcomes.push(CaptureLegOutcome::unavailable(
                        device.id.clone(),
                        CaptureCause::NegotiationFailed,
                    ));
                }
                Err(e) => cerastream_core::jlog!(
                    Error,
                    "capture device '{}' unavailable, skipping: {e}",
                    device.id
                ),
            }
        }
        if outcomes.is_empty() && origin == StartOrigin::Operator {
            return Err(EngineError::CaptureUnavailable {
                message: "capture-source-unavailable: no capture input reached PLAYING".to_string(),
                capture_causes: Vec::new(),
            });
        }
        let causes = match plan_capture_start_with_origin(origin, &outcomes) {
            CaptureStartPlan::Fatal { unavailable } => {
                return Err(none_reached_playing(unavailable))
            }
            CaptureStartPlan::StandbyStart { unavailable } => unavailable,
            CaptureStartPlan::Degraded { degraded } => degraded,
            CaptureStartPlan::Proceed => Vec::new(),
        };
        Ok(SplicedCapture { causes, codecs })
    }

    #[cfg(test)]
    pub(crate) fn set_test_leg_realizer(&self, realizer: std::sync::Arc<super::LegRealizer>) {
        *self.test_leg_realizer.lock() = Some(realizer);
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
        // A close a camera refused earlier is tried again before this pass plans.
        self.kept_capture.retry_unconfirmed();
        let registry: Vec<DiscoveredDevice> = capture_video_devices(&self.device_registry_guard());
        self.note_twins(&registry);
        let (registry, still_here) = self.returning_cameras(registry);
        self.retry_removals(&registry);

        let read = {
            let inner = self.inner.lock();
            if inner.change_in_flight || inner.operator_stop_matched() {
                return;
            }
            inner.session.as_ref().and_then(Session::reserve_sources)
        };
        if let Some(read) = read {
            read.poll();
        }
        let mut edits = CameraEdits::default();
        let (mut notices, work) = self.plan_rebind_tick(registry, &still_here, &mut edits);
        edits.run(Some(&self.kept_capture), Some((&self.inner, CutIn::Camera)));
        for job in work {
            // Before the check that the stream still wants the job: a pick that comes after
            // that check finds the slot taken and waits.
            let Some(_input) = job.inputs.try_open() else {
                continue;
            };
            // Custody of the job on its exact graph: refused once a matched Stop
            // cuts into camera work, and that graph's teardown waits for it.
            let (_release_owner, custody) = {
                let inner = self.inner.lock();
                let Some(session) = inner.session.as_ref().filter(|_| job.wanted(&inner)) else {
                    continue;
                };
                let Ok(custody) =
                    self.admit_native(&inner, &job.pipeline, &session.native, CutIn::Camera, None)
                else {
                    continue;
                };
                (self.kept_capture.hold_job(), custody)
            };
            notices.extend(self.run_rebind_job(&job, &custody));
        }
        for notice in notices {
            self.publish(notice);
        }
    }

    /// The locked half of the tick: teardowns, the rejoin plan, and a SNAPSHOT of
    /// everything each rejoin's probe will need. Returns with the lock released.
    fn plan_rebind_tick(
        &self,
        registry: Vec<DiscoveredDevice>,
        still_here: &StillHere,
        edits: &mut CameraEdits,
    ) -> (Vec<Event>, Vec<RebindJob>) {
        let mut notices: Vec<Event> = Vec::new();
        let mut work: Vec<RebindJob> = Vec::new();
        {
            let mut inner = self.inner.lock();
            // A matched Stop leaves this session's cameras to its retirement.
            if inner.change_in_flight || inner.operator_stop_matched() {
                return (notices, work);
            }
            let Some(session) = inner.session.as_mut() else {
                return (notices, work);
            };
            if session.rebind.is_none() {
                notices.extend(session.cover_silence(Instant::now()));
                return (notices, work);
            }
            let now = session
                .rebind
                .as_ref()
                .map(CaptureRebindCtx::now)
                .unwrap_or_else(Instant::now);
            if session.picture.graph.state.lock().readers != 0 {
                return (notices, work);
            }
            notices.extend(session.consume_losses(edits));
            notices.extend(session.choose_survivor(Instant::now(), edits, false));
            notices.extend(session.lose_silent_camera(Instant::now(), edits));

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
                    notices.push(session.plan_standby(id, None, edits));
                } else if disposition == LossDisposition::CompositionPrimaryLost {
                    if let Some(event) =
                        session.fault_composition("device vanished mid-stream", edits)
                    {
                        notices.push(event);
                    }
                } else {
                    session.plan_degrade(id, edits);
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
                session.plan_failover(edits);
            }

            self.set_aside_taken(&mut inner, &present, still_here);
            let Some(session) = inner.session.as_mut() else {
                return (notices, work);
            };
            // A camera that has a leg is no lost one's return, though a twin's identity fits.
            let present_identity: Vec<(String, Option<String>)> = present
                .iter()
                .filter(|d| session.legs.iter().all(|leg| leg.id != d.id))
                .map(|d| (d.id.clone(), stable_identity(d)))
                .collect();
            for device in &present {
                if session.maybe_promote_operator_active(device, now, edits) {
                    notices.push(capture_promoted_notice(&device.id));
                    break;
                }
            }
            if let (Some(ctx), Some(switch), None) =
                (&mut session.rebind, &session.switch, &session.composition)
            {
                ctx.reserve_returning_owner(
                    &present,
                    &mut session.degraded_inputs,
                    &mut session.capture_targets,
                    switch,
                );
            }
            let rejoins = dedupe_rejoins(plan_rejoins(
                &session.degraded_inputs,
                &present_identity,
                |id| session.remembered_identity(id),
                |id, row| {
                    let own = session.rebind.as_ref().and_then(|ctx| ctx.known.get(id));
                    let mut rows = present.iter().filter(|device| device.id == row);
                    rows.any(|device| still_here.tells_apart(own, device))
                },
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
                let route_id = rj
                    .cleared_degraded_id
                    .as_deref()
                    .unwrap_or(rj.present_id.as_str());
                if session.picture.removals.holds(route_id)
                    || session.picture.removals.holds(&device.id)
                {
                    continue;
                }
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
                // plan_rejoins matched the route's current identity. A prior
                // occupant's orientation must not veto this camera's move.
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
                    inputs: session.native.inputs.for_rejoin(),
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
}

impl Session {
    /// During a rebuild even an attached spare can still be warming.
    /// Stand by without degrading that open until it shows progress.
    pub(super) fn plan_failover(&mut self, edits: &mut CameraEdits) {
        let Some(first) = self.select_failover_leg().or_else(|| {
            self.legs
                .iter()
                .any(|leg| leg.id == STANDBY_LEG_ID)
                .then(|| STANDBY_LEG_ID.to_string())
        }) else {
            return;
        };
        self.set_active_leg(&first, edits);
    }

    #[cfg(test)]
    pub(super) fn repoint_active_to_first_leg(&mut self) {
        let mut edits = CameraEdits::default();
        self.plan_failover(&mut edits);
        edits.run(None, None);
    }

    /// The single active-pad actuator both the degrade fail-over and the
    /// operator-source re-promotion route through.
    pub(super) fn set_active_leg(&mut self, id: &str, edits: &mut CameraEdits) -> bool {
        let pad = self.leg_pad(id).cloned();
        let (Some(switch), Some(pad)) = (&self.switch, pad) else {
            return false;
        };
        let mut next_switch = self.switch_engine.clone();
        if let Err(error) = next_switch.switch_to(id) {
            cerastream_core::jlog!(Error, "capture automatic switch refused '{id}': {error}");
            return false;
        }
        if !edits.select(self, switch, pad) {
            return false;
        }
        self.switch_engine = next_switch;
        // The admitted camera cut, not the number of degraded inputs, owns
        // the clock and clamp. A refused rejoin leaves both intact.
        if self.rebind.is_some() {
            if id == STANDBY_LEG_ID {
                self.record_standby();
            } else if self.active == STANDBY_LEG_ID {
                self.leave_standby();
            }
        }
        self.switched(id);
        self.automatic_failover = Some(super::rate_adapt::AutomaticFailover {
            input_id: id.to_string(),
            since: Instant::now(),
        });
        true
    }

    /// Commit the input and its codec together after switch admission. Network
    /// sessions have no capture routes and keep their asynchronous codec cell.
    pub(super) fn record_active_input(&mut self, id: &str) {
        if let Some(ctx) = &self.rebind {
            *self.input_codec.lock() = ctx.codecs.get(id).cloned();
        }
        id.clone_into(&mut self.active);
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
    fn maybe_promote_operator_active(
        &mut self,
        device: &DiscoveredDevice,
        now: Instant,
        edits: &mut CameraEdits,
    ) -> bool {
        let Some(intent) = self.rebind.as_ref().and_then(|c| c.operator_active.clone()) else {
            return false;
        };
        let sid = stable_identity(device);
        if self.active == device.id || !intent.matches(&device.id, sid.as_deref()) {
            return false;
        }
        // Another one with its serial does not replace the pick while that is live or waited
        // for. The commit of a rejoin ends the wait, also for a camera that replaces it.
        let mut waiting = self.degraded_inputs.iter();
        let mut legs = self.legs.iter();
        if device.id != intent.id
            && (legs.any(|leg| leg.id == intent.id) || waiting.any(|id| *id == intent.id))
        {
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
        if !self.set_active_leg(&device.id, edits) {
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

    /// The lost camera `from` waits under the ID `to` from now on.
    fn rename_waiting(&mut self, from: &str, to: &str) {
        for id in self.degraded_inputs.iter_mut().filter(|id| *id == from) {
            to.clone_into(id);
        }
        if let Some(target) = self.capture_targets.remove(from) {
            self.capture_targets.insert(to.to_owned(), target);
        }
        if let Some(ctx) = self.rebind.as_mut() {
            ctx.rename_route(from, to);
        }
    }

    /// The cameras this stream lost, each with the identity its return is matched by.
    pub(super) fn lost_cameras(&self) -> Vec<(String, Option<String>)> {
        let lost = self.degraded_inputs.iter();
        lost.map(|id| (id.clone(), self.remembered_identity(id)))
            .collect()
    }
}
