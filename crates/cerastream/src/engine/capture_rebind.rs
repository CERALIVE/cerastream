//! Mid-stream capture-leg rebind (Todo 35, L6): the run-loop tick that reconciles
//! the live session's capture legs against the hotplug `DeviceRegistry` — tearing
//! down a leg whose device vanished and re-splicing a degraded device that
//! returned, under a bounded attempt budget. It reuses the SAME device-monitor
//! stream `list-devices` and the audio meter consume; there is no parallel
//! hotplug mechanism. `docs/notes/capture-leg-resilience.md` records the policy.

use std::collections::BTreeMap;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_core::graph::{Overrides, VideoCodec};
use cerastream_core::sources::{stable_identity, DiscoveredDevice};
use cerastream_hal::HardwareKind;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;

use super::capture::{
    probe_capture_leg_spec, realize_capture_leg, CaptureIntent, CaptureLegBuild, RealizedCaptureLeg,
};
use super::capture_resilience::{
    capture_degraded_notice, capture_promoted_notice, capture_rejoined_notice, plan_capture_start,
    plan_rejoins, reconcile_capture_legs, ActiveIntent, CaptureLegOutcome, CaptureStartPlan,
    LegReadiness,
};
use super::devices::{capture_video_devices, CaptureFamily};
use super::held_devices::{held_for, merge_held};
use super::{Engine, Leg, Session};

/// Post-splice bus-error attribution + degrade: the same reconciliation this tick
/// performs, driven by a leg's own GStreamer failure instead of a hotplug vanish.
pub(super) mod bus_error;

/// The pre-flight probe bound at start (the full negotiation budget, matching the
/// audio `probe_alsa_open`); the mid-stream rebind uses a shorter bound so the
/// supervision-loop tick that probes a returned device stays responsive.
const START_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const REBIND_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// The owned build context a capture-leg transcode session keeps so the rebind can
/// re-splice a returned device's leg with the same parameters the start used, plus
/// the per-device attempt counter that bounds the rebind loop.
pub(crate) struct CaptureRebindCtx {
    pub out_caps: String,
    pub intent: CaptureIntent,
    pub selected: Option<String>,
    pub overrides: Overrides,
    pub platform: HardwareKind,
    pub video: VideoCodec,
    /// The operator's capture-MODE pick, retained so a hotplug re-splice restores
    /// the SAME family. Dropping it would silently demote a device back to its
    /// precedence family on the first replug.
    pub input_mode: Option<CaptureFamily>,
    pub attempts: BTreeMap<String, u32>,
    /// The operator's intended active source (Todo 36), distinct from the CURRENT
    /// active leg (a fallback after a degrade): the re-promotion target.
    pub operator_active: Option<ActiveIntent>,
    /// Reboot-stable identity per capture leg id, so a degraded id's remembered
    /// identity resolves a renumbered return.
    pub identities: BTreeMap<String, Option<String>>,
    /// The operator's OWN selection when it degraded at start, so the start
    /// notice can say the stream is holding rather than silently switching.
    pub degraded_selected: Option<String>,
}

#[cfg(test)]
impl CaptureRebindCtx {
    /// A minimal context carrying only the start-policy record, for tests that
    /// drive the start notices on a fake session.
    pub(crate) fn fake_degraded_selected(id: &str) -> Self {
        Self {
            out_caps: String::new(),
            intent: CaptureIntent::Auto,
            selected: None,
            overrides: Overrides::default(),
            platform: HardwareKind::Generic,
            video: VideoCodec::H264,
            input_mode: None,
            attempts: BTreeMap::new(),
            operator_active: None,
            identities: BTreeMap::new(),
            degraded_selected: Some(id.to_string()),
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
        if let Some(switch) = &self.switch {
            switch.release_request_pad(&leg.sink_pad);
        }
        for element in &leg.elements {
            let _ = element.set_state(gst::State::Null);
            let _ = self.pipeline.remove(element);
        }
        let _ = self.switch_engine.source_lost(id);
    }
}

impl Engine {
    /// Probe one capture leg to PLAYING readiness and, when playable, splice it —
    /// the production probe-then-splice the degrade/rebind paths share. `Ok(None)`
    /// means signal-less (degrade), `Err` a build failure. Delegated to the test
    /// realizer when one is installed so the behavior runs without hardware.
    pub(crate) fn realize_capture_leg_probed(
        &self,
        pipeline: &gst::Pipeline,
        switch: &gst::Element,
        build: &CaptureLegBuild,
        device: &DiscoveredDevice,
        index: usize,
        timeout: Duration,
    ) -> Result<Option<RealizedCaptureLeg>, EngineError> {
        #[cfg(test)]
        let test_realizer = self.test_leg_realizer.lock().clone();
        #[cfg(test)]
        if let Some(realizer) = test_realizer {
            return realizer(pipeline, switch, &device.id, index);
        }
        let spec = bus_error::named_capture_leg_spec(build, device)?;
        match probe_capture_leg_spec(&spec, timeout)? {
            LegReadiness::SignalLess => Ok(None),
            LegReadiness::Playable => realize_capture_leg(pipeline, switch, &spec, index).map(Some),
        }
    }

    /// Probe and splice the discoverable capture legs, applying the degrade policy
    /// (Todo 35): playable legs are pushed onto `legs`; the signal-less ids are
    /// returned as the degraded set. A build failure of the explicitly-selected
    /// device stays fatal; when NO capture leg can play the typed
    /// `capture-source-unavailable` error is returned (only-source-missing).
    pub(crate) fn splice_capture_legs(
        &self,
        pipeline: &gst::Pipeline,
        switch: &gst::Element,
        build: &CaptureLegBuild,
        devices: &[DiscoveredDevice],
        selected: Option<&str>,
        legs: &mut Vec<Leg>,
    ) -> Result<Vec<String>, EngineError> {
        let mut outcomes: Vec<CaptureLegOutcome> = Vec::new();
        for device in devices {
            match self.realize_capture_leg_probed(
                pipeline,
                switch,
                build,
                device,
                legs.len(),
                START_PROBE_TIMEOUT,
            ) {
                Ok(Some(realized)) => {
                    legs.push(Leg {
                        id: device.id.clone(),
                        sink_pad: realized.sink_pad,
                        elements: realized.elements,
                        is_capture: true,
                        held_device: held_for(build, device),
                    });
                    outcomes.push(CaptureLegOutcome::playable(device.id.clone()));
                }
                Ok(None) => outcomes.push(CaptureLegOutcome::signal_less(device.id.clone())),
                Err(e) if selected == Some(device.id.as_str()) => return Err(e),
                Err(e) => eprintln!("capture device '{}' unavailable, skipping: {e}", device.id),
            }
        }
        match plan_capture_start(&outcomes) {
            CaptureStartPlan::Fatal { unavailable } => Err(EngineError::ParamsInvalid(format!(
                "capture-source-unavailable: no capture input reached PLAYING \
                 (signal-less: {})",
                unavailable.join(", ")
            ))),
            CaptureStartPlan::Degraded { degraded } => Ok(degraded),
            CaptureStartPlan::Proceed => Ok(Vec::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_leg_realizer(&self, realizer: std::sync::Arc<super::LegRealizer>) {
        *self.test_leg_realizer.lock() = Some(realizer);
    }

    /// Reconcile the live session's capture legs against the hotplug registry:
    /// tear down a leg whose device vanished (degrade + fail over to the remaining
    /// legs / pattern fill) and re-splice a degraded device that returned and
    /// probes playable, bounded by the per-device attempt budget. Idle/passthrough/
    /// test-pattern sessions (no rebind context) are a no-op. Driven from `run.rs`.
    pub fn capture_rebind_tick(&self) {
        let registry: Vec<DiscoveredDevice> = capture_video_devices(&self.device_registry_guard());

        let mut notices: Vec<Event> = Vec::new();
        {
            let mut inner = self.inner.lock();
            let Some(session) = inner.session.as_mut() else {
                return;
            };
            if session.rebind.is_none() {
                return;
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
            let actions = reconcile_capture_legs(
                &live_capture,
                &session.degraded_inputs,
                &present_ids,
                |id| {
                    session
                        .rebind
                        .as_ref()
                        .and_then(|c| c.attempts.get(id).copied())
                        .unwrap_or(0)
                },
            );

            for id in &actions.teardown {
                session.degrade_capture_leg(id);
                notices.push(capture_degraded_notice(id, "device vanished mid-stream"));
            }
            if actions.teardown.iter().any(|id| id == &session.active) {
                session.repoint_active_to_first_leg();
            }

            let present_identity: Vec<(String, Option<String>)> = present
                .iter()
                .map(|d| (d.id.clone(), stable_identity(d)))
                .collect();
            let rejoins = plan_rejoins(
                &session.degraded_inputs,
                &present_identity,
                |id| session.remembered_identity(id),
                |id| session.rebind_attempts(id),
            );
            for rj in &rejoins {
                let Some(device) = present.iter().find(|d| d.id == rj.present_id) else {
                    continue;
                };
                if let Some(stale) = &rj.cleared_degraded_id {
                    session.degraded_inputs.retain(|d| d != stale);
                }
                self.rejoin_and_notify(session, device, &mut notices);
            }
        }
        for notice in notices {
            self.publish(notice);
        }
    }

    /// Re-splice a returned device and publish its rejoin notice, re-promoting it
    /// to active (with a promote notice) when it is the operator's source.
    fn rejoin_and_notify(
        &self,
        session: &mut Session,
        device: &DiscoveredDevice,
        notices: &mut Vec<Event>,
    ) {
        if self.rebind_one(session, device) {
            notices.push(capture_rejoined_notice(&device.id));
            if session.maybe_promote_operator_active(device) {
                notices.push(capture_promoted_notice(&device.id));
            }
        }
    }

    /// Probe-and-re-splice one returned device onto the live switch. Returns
    /// `true` when it rejoined. On failure the per-device attempt counter is bumped
    /// so a device stuck below readiness eventually stops being retried.
    fn rebind_one(&self, session: &mut Session, device: &DiscoveredDevice) -> bool {
        let Some(switch) = session.switch.clone() else {
            return false;
        };
        let pipeline = session.pipeline.clone();
        let index = session.legs.len();
        let Some(build) = session.rebind.as_ref().map(CaptureRebindCtx::leg_build) else {
            return false;
        };
        let realized = self.realize_capture_leg_probed(
            &pipeline,
            &switch,
            &build,
            device,
            index,
            REBIND_PROBE_TIMEOUT,
        );
        match realized {
            Ok(Some(leg)) => {
                for element in &leg.elements {
                    let _ = element.sync_state_with_parent();
                }
                session.legs.push(Leg {
                    id: device.id.clone(),
                    sink_pad: leg.sink_pad,
                    elements: leg.elements,
                    is_capture: true,
                    held_device: held_for(&build, device),
                });
                if session.switch_engine.state(&device.id).is_some() {
                    let _ = session.switch_engine.source_reattached(&device.id);
                } else {
                    let _ = session
                        .switch_engine
                        .add_source(&device.id)
                        .and_then(|_| session.switch_engine.pre_rolled(&device.id));
                }
                session.degraded_inputs.retain(|d| d != &device.id);
                if let Some(ctx) = session.rebind.as_mut() {
                    ctx.attempts.remove(&device.id);
                    ctx.identities
                        .insert(device.id.clone(), stable_identity(device));
                }
                true
            }
            _ => {
                if let Some(ctx) = session.rebind.as_mut() {
                    *ctx.attempts.entry(device.id.clone()).or_insert(0) += 1;
                }
                false
            }
        }
    }
}

impl Session {
    /// Point the active input at the first still-present leg after the active leg
    /// was torn down — the fallbackswitch fail-over the degrade relies on.
    pub(super) fn repoint_active_to_first_leg(&mut self) {
        let Some(first) = self.legs.first().map(|l| l.id.clone()) else {
            return;
        };
        self.set_active_leg(&first);
    }

    /// The single active-pad actuator both the degrade fail-over and the
    /// operator-source re-promotion route through.
    fn set_active_leg(&mut self, id: &str) {
        let pad = self.leg_pad(id).cloned();
        if let (Some(switch), Some(pad)) = (&self.switch, pad) {
            switch.set_property("active-pad", &pad);
        }
        let _ = self.switch_engine.switch_to(id);
        self.active = id.to_string();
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
    fn maybe_promote_operator_active(&mut self, device: &DiscoveredDevice) -> bool {
        let Some(intent) = self.rebind.as_ref().and_then(|c| c.operator_active.clone()) else {
            return false;
        };
        let sid = stable_identity(device);
        if self.active == device.id || !intent.matches(&device.id, sid.as_deref()) {
            return false;
        }
        self.set_active_leg(&device.id);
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

    /// The per-device rebind attempt count so far (0 when none/no ctx).
    fn rebind_attempts(&self, id: &str) -> u32 {
        self.rebind
            .as_ref()
            .and_then(|c| c.attempts.get(id).copied())
            .unwrap_or(0)
    }
}
