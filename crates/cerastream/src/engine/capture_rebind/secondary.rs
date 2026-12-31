use cerastream_ipc::error::CaptureCause;
use gstreamer::prelude::*;

use crate::engine::capture::resolve::sysfs_root;
use crate::engine::capture::{
    prepare_capture_leg, probe_secondary_leg, CaptureLegSpecError, PreparedCaptureLeg,
};
use crate::engine::capture_resilience::capture_degraded_notice;
use crate::engine::composition::{
    op, secondary_capture_unavailable, secondary_unavailable, ChangeFailure, CompositionSession,
    Cover, Incoming, Opened, Restoration, SECONDARY_PAD_INDEX,
};
use crate::engine::held_devices::{another_camera, held_for};
use crate::engine::{authority::CutIn, config_change::ChangeClaim, Inner};
use cerastream_core::sources::DiscoveredDevice;
use cerastream_core::switching::SwitchEngine;
use std::sync::{mpsc, Arc};

use super::rejoin::{prepare_switch, record_attached};
use super::{
    bus_error, CaptureLegTarget, Engine, EngineError, Event, Instant, Leg, LegReadiness, Opener,
    RebindJob, Session, START_PROBE_TIMEOUT,
};

/// A probed replacement not yet enrolled in the live pipeline.
pub(in crate::engine) struct PreparedSecondary {
    job: RebindJob,
    leg: PreparedCaptureLeg,
}

impl Engine {
    pub(in crate::engine) fn prepare_composition_secondary(
        &self,
        input_id: &str,
        alpha: Option<f64>,
        claim: Option<Arc<ChangeClaim>>,
    ) -> Result<Option<PreparedSecondary>, EngineError> {
        // The cameras the change was validated against: discovery alone misses one that an
        // earlier swap has just closed.
        let device = self
            .build_cameras()
            .into_iter()
            .find(|device| device.id == input_id)
            .ok_or_else(|| secondary_unavailable(input_id))?;
        let (job, custody, stop) = {
            let inner = self.inner.lock();
            let session = inner.session.as_ref().ok_or(EngineError::NotStreaming)?;
            let composition = session
                .composition
                .as_ref()
                .ok_or_else(|| EngineError::ParamsInvalid("composition is not active".into()))?;
            if composition.secondary_input_id == input_id {
                return Ok(None);
            }
            let custody = self.admit_native(
                &inner,
                &session.pipeline,
                &session.native,
                CutIn::Camera,
                claim,
            )?;
            let route_id = composition.secondary_input_id.clone();
            let build = session
                .rebind
                .as_ref()
                .and_then(|context| context.snapshot_build(&route_id))
                .ok_or_else(|| {
                    EngineError::Internal("composition secondary has no rebind route".into())
                })?;
            let target = CaptureLegTarget::Compositor {
                element: composition.element.clone(),
                pad_index: SECONDARY_PAD_INDEX,
                alpha,
                rectangle: session
                    .capture_targets
                    .get(&route_id)
                    .and_then(CaptureLegTarget::rectangle),
            };
            let job = RebindJob {
                session_id: session.session_id.clone(),
                device,
                pipeline: session.pipeline.clone(),
                target,
                build,
                stand_in: None,
                kept: None,
                source_mode: None,
                route_id,
                index: SECONDARY_PAD_INDEX as usize,
                inputs: session.native.inputs.clone(),
            };
            (job, custody, inner.held_record().cloned())
        };
        // A rejoin under way may have this place in the layout, or this very camera. The
        // operator's pick goes first, so the rejoin closes what it opened and leaves.
        let busy = || secondary_capture_unavailable(&job.device.id, CaptureCause::DeviceBusy);
        let picked = job.inputs.pick();
        #[cfg(test)]
        crate::engine::composition::reach(&job.pipeline, "swap-wait", false);
        let _input = picked
            .take(Instant::now() + START_PROBE_TIMEOUT, || {
                stop.as_ref()
                    .is_some_and(|stop| stop.cuts_in(CutIn::Camera))
            })
            .ok_or_else(busy)?;

        #[cfg(test)]
        self.pause_swap_preparation();
        // A camera whose earlier close is still unconfirmed is not opened again,
        // read before the spec (it may read the device: HDMI timings) and the probe.
        let held = || self.camera_held(&job.device).then(busy);
        if let Some(busy) = held() {
            return Err(busy);
        }
        let prepare = custody.next::<op::Prepare>("swap-prepare")?;
        #[cfg(test)]
        let spec = self.layout_test_spec.lock().take();
        #[cfg(not(test))]
        let spec = None;
        let spec = match spec.map_or_else(
            || {
                let build = job.build.leg_build().secondary_build(&job.device);
                bus_error::named_capture_leg_spec(&build.leg_build(), &job.device)
            },
            Ok,
        ) {
            Ok(spec) => spec,
            Err(CaptureLegSpecError::Unavailable(cause)) => {
                return Err(secondary_capture_unavailable(&job.device.id, cause));
            }
            Err(CaptureLegSpecError::Engine(error)) => return Err(error),
        };
        drop(prepare);
        let moved = || {
            super::moved_route(&spec, &job.device)
                .map(|cause| secondary_capture_unavailable(&job.device.id, cause))
        };
        if let Some(refused) = held().or_else(moved) {
            return Err(refused);
        }
        #[cfg(test)]
        self.pause_swap_preparation();
        let _probe = custody.next::<op::Probe>("swap-probe")?;
        self.record_opening(&job, Opener::Swap);
        let leg = match probe_secondary_leg(&spec, &self.kept_capture, stop)? {
            LegReadiness::Playable => prepare_capture_leg(&spec)?,
            LegReadiness::Unavailable(cause) => {
                return Err(secondary_capture_unavailable(&job.device.id, cause));
            }
        };
        if let Some(graph) = crate::engine::launch_watch::watch(&job.pipeline) {
            graph.opened(&job.device.id, &leg.elements);
        }
        Ok(Some(PreparedSecondary { job, leg }))
    }

    #[cfg(test)]
    fn pause_swap_preparation(&self) {
        let barrier = self.layout_probe_barrier.lock().take();
        if let Some((entered, resume)) = barrier {
            let _ = entered.send(());
            let _ = resume.recv_timeout(std::time::Duration::from_secs(5));
        }
    }
}

impl PreparedSecondary {
    pub(in crate::engine) fn plan(self, session: &Session) -> Result<SecondarySwap, ChangeFailure> {
        if !runs(&self.job, session) {
            return Err(EngineError::NotStreaming.into());
        }
        let admitted = session
            .native
            .steps()
            .open()
            .ok_or(EngineError::StartCancelled)?;
        let on_air = |id: &str| session.legs.iter().find(|leg| leg.id == id);
        let old = on_air(&self.job.route_id);
        let layout = session.composition.as_ref();
        let main = layout.and_then(|layout| on_air(&layout.primary_input_id));
        let plugged = |leg: &Leg| match leg.held_device.as_deref() {
            Some(held) => Some(Plugged(held.clone(), true)),
            None => Some(Plugged(
                session.cameras.place(&leg.id)?.camera()?.clone(),
                false,
            )),
        };
        Ok(SecondarySwap {
            replaces: old.map(|leg| Opened::of(&leg.elements)).unwrap_or_default(),
            prepared: self,
            admitted,
            running: Running {
                main_away: layout.map(|layout| (layout.down_since(), layout.cover)),
                main: main.and_then(plugged),
                old: old.and_then(plugged),
            },
        })
    }
}

pub(in crate::engine) struct SecondarySwap {
    prepared: PreparedSecondary,
    replaces: Opened,
    admitted: crate::engine::audio_mix::Opening,
    running: Running,
}

/// The layout on air as the change found it.
struct Running {
    main_away: Option<(Option<Instant>, Cover)>,
    main: Option<Plugged>,
    old: Option<Plugged>,
}

/// The record of an open camera, and whether that is a libuvc open. One hides its own node,
/// so only its USB port tells whether the camera is there.
struct Plugged(DiscoveredDevice, bool);

impl Plugged {
    /// Only what is proven counts: discovery that is busy and a failed read tell nothing.
    fn gone(&self, engine: &Engine) -> bool {
        let Self(camera, hidden) = self;
        if !hidden {
            let Ok(devices) = engine.device_registry.try_lock() else {
                return false;
            };
            let row = devices.get(&camera.id);
            if row.is_some_and(|row| !another_camera(row, camera)) {
                return false;
            }
        }
        let unit = camera.usb_attachment.as_ref();
        unit.map_or(!hidden, |unit| unit.gone(&sysfs_root()))
    }
}

/// The new camera, open in the live graph beside the running layout. Its first picture
/// waits at its unlinked tail, so nothing on air knows of it yet.
pub(in crate::engine) struct LiveSecondary {
    job: RebindJob,
    admitted: crate::engine::audio_mix::Opening,
    running: Running,
    camera: Plugged,
    elements: Vec<gstreamer::Element>,
    tail: HeldPush,
    picture: mpsc::Receiver<()>,
}

/// The old camera's pad and its held push, or neither once that camera is gone.
type Freed = (Option<gstreamer::Pad>, Option<HeldPush>);

/// The compositor pad the new camera feeds, and the camera that had it.
struct Place {
    sink: gstreamer::Pad,
    old: Option<HeldPush>,
    reused: bool,
}

pub(in crate::engine) struct StagedSecondary {
    new: LiveSecondary,
    place: Place,
}

fn refused(why: &str) -> ChangeFailure {
    ChangeFailure {
        reason: format!("inset camera {why}"),
        restoration: Restoration::NeverChanged,
    }
}

impl SecondarySwap {
    pub(in crate::engine) fn start(self, engine: &Engine) -> Result<LiveSecondary, ChangeFailure> {
        let Self {
            prepared: PreparedSecondary { job, leg },
            replaces,
            admitted,
            running,
        } = self;
        // The probe's checks ran before this leg was built: a camera that has left
        // its verified attachment since is refused before it opens.
        if let Some(cause) = super::moved_leg(&leg.elements, &job.device) {
            return Err(secondary_capture_unavailable(&job.device.id, cause).into());
        }
        let (elements, (tail, picture)) =
            leg.attach_with(&job.pipeline, |tail| Ok(HeldPush::first_picture(tail)))?;
        update_layout(engine, &job, |layout| {
            layout.incoming = Some(Incoming {
                opened: Opened::of(&elements),
                replaces,
                lost: false,
                placed: false,
            });
        });
        let hidden = held_for(&job.build.leg_build(), &job.device).is_some();
        let new = LiveSecondary {
            camera: Plugged(job.device.clone(), hidden),
            job,
            admitted,
            running,
            elements,
            tail,
            picture,
        };
        let mut elements = new.elements.iter().rev();
        if let Err(error) = elements.try_for_each(gstreamer::Element::sync_state_with_parent) {
            new.discard(engine);
            return Err(
                EngineError::Internal(format!("start composition secondary: {error}")).into(),
            );
        }
        Ok(new)
    }
}

fn main_lost() -> ChangeFailure {
    refused("not needed: the main camera was lost")
}

/// Not after a Stop.
fn still_open(inner: &Inner, attempt: &str) -> Result<(), ChangeFailure> {
    if !inner.stop_ledger.change.is_open(attempt) || inner.quarantined() {
        return Err(EngineError::StartCancelled.into());
    }
    Ok(())
}

fn runs(job: &RebindJob, session: &Session) -> bool {
    session.session_id == job.session_id && session.pipeline == job.pipeline
}

fn update_layout(engine: &Engine, job: &RebindJob, write: impl FnOnce(&mut CompositionSession)) {
    let mut inner = engine.inner.lock();
    let session = inner.session.as_mut().filter(|s| runs(job, s));
    if let Some(layout) = session.and_then(|s| s.composition.as_mut()) {
        write(layout);
    }
}

impl LiveSecondary {
    /// Wait for its first picture, then give it the old camera's place in one step. A
    /// refusal before that step has nothing to undo: only this camera is dropped.
    pub(in crate::engine) fn swap(
        self,
        engine: &Engine,
        attempt: &str,
    ) -> Result<StagedSecondary, ChangeFailure> {
        let placed = self.wait_for_place(engine, attempt).and_then(|place| {
            let mut failure = refused("sends a format the layout refuses");
            if place.reused || self.fits(&place.sink) {
                match self.tail.0.link(&place.sink) {
                    Ok(_) => return Ok(place),
                    Err(error) => failure.reason = format!("link replacement secondary: {error}"),
                }
            }
            failure.restoration = self.give_back(engine, &place);
            Err(failure)
        });
        match placed {
            Ok(place) => Ok(StagedSecondary { new: self, place }),
            Err(failure) => {
                self.discard(engine);
                Err(failure)
            }
        }
    }

    fn wait_for_place(&self, engine: &Engine, attempt: &str) -> Result<Place, ChangeFailure> {
        let until = Instant::now() + START_PROBE_TIMEOUT;
        // A graph still assembled in NULL has no running sources.
        let mut shown = self.job.pipeline.current_state() == gstreamer::State::Null;
        loop {
            still_open(&engine.inner.lock(), attempt)?;
            let gone = |camera: &Option<Plugged>| camera.as_ref().is_some_and(|c| c.gone(engine));
            if self.camera.gone(engine) {
                return Err(refused("disappeared before install"));
            }
            if gone(&self.running.main) {
                return Err(main_lost());
            }
            if gone(&self.running.old) {
                self.lose_old(engine);
            }
            let freed = self.take_place(&mut engine.inner.lock(), attempt, shown)?;
            if let Some((sink, old)) = freed {
                let reused = sink.is_some();
                let request = || self.job.target.request_pad(self.job.index);
                let sink = sink.map_or_else(request, Ok)?;
                return Ok(Place { sink, old, reused });
            }
            let left = until.saturating_duration_since(Instant::now());
            match self.picture.recv_timeout(left.min(super::SLICE)) {
                Ok(()) => shown = true,
                Err(mpsc::RecvTimeoutError::Timeout) if !left.is_zero() => {}
                Err(_) => return Err(refused("did not deliver a picture in time")),
            }
        }
    }

    /// Under `inner`: the old camera's own loss either came first, and its removal frees the
    /// pad, or finds the pad taken and leaves it alone.
    fn take_place(
        &self,
        inner: &mut Inner,
        attempt: &str,
        shown: bool,
    ) -> Result<Option<Freed>, ChangeFailure> {
        still_open(inner, attempt)?;
        let session = inner.session.as_mut().filter(|s| runs(&self.job, s));
        let session = session.ok_or(EngineError::NotStreaming)?;
        let sink = session.leg_pad(&self.job.route_id).cloned();
        let layout = session.composition.as_mut();
        let layout = layout.ok_or(EngineError::NotStreaming)?;
        // Its recovery waits for this change to end, and can have a working inset to use.
        if Some((layout.down_since(), layout.cover)) != self.running.main_away {
            return Err(main_lost());
        }
        let new = layout.incoming.as_mut();
        let new = new.ok_or(EngineError::NotStreaming)?;
        if new.lost {
            return Err(refused("failed before its first picture"));
        }
        if !shown {
            return Ok(None);
        }
        let Some(sink) = sink else {
            let removed = self.job.target.element().static_pad("sink_1").is_none();
            return Ok(removed.then_some((None, None)));
        };
        if !self.fits(&sink) {
            return Err(refused("sends a format the layout refuses"));
        }
        // An unlinked push would stop the old camera's streaming task before a refused
        // write could restore the peer. That task owns its pad's stream lock while it
        // runs, so its next push is held at the pad instead.
        let peer = sink.peer();
        let old = peer.as_ref().map(HeldPush::at);
        if let Some(peer) = &peer {
            peer.unlink(&sink)
                .map_err(|e| EngineError::Internal(format!("unlink old secondary: {e}")))?;
        }
        new.placed = true;
        Ok(Some((Some(sink), old)))
    }

    fn fits(&self, sink: &gstreamer::Pad) -> bool {
        let caps = self.tail.0.current_caps();
        caps.is_none_or(|caps| sink.query_accept_caps(&caps))
    }

    /// The supervision tick, which finds an unplugged camera, stands still during a change.
    fn lose_old(&self, engine: &Engine) {
        let id = &self.job.route_id;
        let mut edits = super::CameraEdits::held_by(Some(&engine.kept_capture));
        {
            let mut inner = engine.inner.lock();
            let stopped = inner.operator_stop_matched();
            let session = inner.session.as_mut().filter(|s| runs(&self.job, s));
            let Some(session) = session.filter(|s| !stopped && s.leg_pad(id).is_some()) else {
                return;
            };
            session.plan_degrade(id, &mut edits);
        }
        edits.run(
            Some(&engine.kept_capture),
            Some((&engine.inner, CutIn::Camera)),
        );
        engine.publish(capture_degraded_notice(
            id,
            "device vanished mid-stream",
            None,
        ));
    }

    /// The old camera gets its pad back, unless it was lost meanwhile.
    fn give_back(&self, engine: &Engine, place: &Place) -> Restoration {
        let _ = self.tail.0.unlink(&place.sink);
        if place.reused {
            let mut inner = engine.inner.lock();
            let live = inner.session.as_mut().filter(|s| runs(&self.job, s));
            if live
                .as_ref()
                .is_none_or(|s| s.leg_pad(&self.job.route_id).is_some())
            {
                // From here on its loss frees the pad again.
                let layout = live.and_then(|s| s.composition.as_mut());
                if let Some(new) = layout.and_then(|layout| layout.incoming.as_mut()) {
                    new.placed = false;
                }
                return relink(place.old.as_ref().map(|old| &old.0), &place.sink);
            }
        }
        self.job.target.release_pad(&place.sink);
        Restoration::Restored
    }

    fn discard(self, engine: &Engine) {
        let Self {
            job,
            admitted,
            elements,
            tail,
            ..
        } = self;
        let mut edits = super::CameraEdits::default();
        edits.discard(admitted, job.pipeline.clone(), elements);
        edits.run(
            Some(&engine.kept_capture),
            Some((&engine.inner, CutIn::Layout)),
        );
        // A Stop leaves the close to its teardown, which a held push would stall.
        drop(tail);
        update_layout(engine, &job, |layout| {
            let new = layout.incoming.take();
            layout.closed = new.map(|new| new.opened).unwrap_or_default();
        });
    }
}

impl StagedSecondary {
    /// The switch engine with the new camera in it, if its session is still live.
    pub(in crate::engine) fn admit(&self, session: &Session) -> Option<SwitchEngine> {
        let live = runs(&self.new.job, session) && session.composition.is_some();
        live.then(|| prepare_switch(session, &self.new.job).ok())
            .flatten()
    }

    pub(in crate::engine) fn rollback(self, engine: &Engine) -> Restoration {
        let restoration = self.new.give_back(engine, &self.place);
        drop(self.place);
        self.new.discard(engine);
        restoration
    }

    pub(in crate::engine) fn install(
        self,
        mut switch: SwitchEngine,
        session: &mut Session,
        edits: &mut super::CameraEdits,
    ) -> Vec<Event> {
        let Self { new, place } = self;
        let LiveSecondary {
            job,
            elements,
            tail,
            ..
        } = new;
        let old = session.legs.iter().find(|leg| leg.id == job.route_id);
        let closed = old.and_then(|leg| leg.held_device.clone());
        edits.remove(session, &job.route_id, false);
        if let Some(held) = place.old {
            held.until_closed();
        }
        let _ = switch.source_lost(&job.route_id);
        session.switch_engine = switch;
        let mut notices = Vec::new();
        let leg = super::RealizedCaptureLeg {
            sink_pad: place.sink,
            elements,
        };
        record_attached(&mut notices, session, &job, leg, edits);
        let mut lost = false;
        if let Some(layout) = session.composition.as_mut() {
            if let Some(new) = layout.incoming.take() {
                lost = new.lost;
                layout.closed = new.replaces;
            }
        }
        if lost {
            // It delivered a picture, so this is a loss like any other.
            tail.until_closed();
            session.plan_degrade(&job.device.id, edits);
            notices.push(capture_degraded_notice(
                &job.device.id,
                "capture error mid-stream",
                None,
            ));
        }
        if let (Some(camera), Some(ctx)) = (closed, session.rebind.as_mut()) {
            let now = ctx.now();
            ctx.keep_listed(camera, Opener::Swap, Some(now));
        }
        notices
    }
}

/// A camera's next push, held at its pad until this is dropped.
struct HeldPush(gstreamer::Pad, Option<gstreamer::PadProbeId>);

impl HeldPush {
    fn at(pad: &gstreamer::Pad) -> Self {
        let probe = pad.add_probe(gstreamer::PadProbeType::BLOCK_DOWNSTREAM, |_pad, _info| {
            #[cfg(test)]
            if matches!(_info.data, Some(gstreamer::PadProbeData::Buffer(_))) {
                reached_held(_pad);
            }
            gstreamer::PadProbeReturn::Ok
        });
        Self(pad.clone(), probe)
    }

    /// The first picture of a camera, and word of it. Its format goes ahead of it.
    fn first_picture(pad: &gstreamer::Pad) -> (Self, mpsc::Receiver<()>) {
        let (sent, picture) = mpsc::sync_channel(1);
        let mask = gstreamer::PadProbeType::BLOCK | gstreamer::PadProbeType::BUFFER;
        let probe = pad.add_probe(mask, move |_, _| {
            let _ = sent.try_send(());
            gstreamer::PadProbeReturn::Ok
        });
        (Self(pad.clone(), probe), picture)
    }

    /// Never let it into the unlinked pad: the camera's close flushes it.
    fn until_closed(mut self) {
        self.1 = None;
    }
}

impl Drop for HeldPush {
    fn drop(&mut self) {
        if let Some(probe) = self.1.take() {
            self.0.remove_probe(probe);
        }
    }
}

/// Test seam: signal once a buffer reaches this held pad, just before it parks.
#[cfg(test)]
pub(in crate::engine) static PUSH_HELD: parking_lot::Mutex<
    Vec<(gstreamer::Pad, tokio::sync::oneshot::Sender<()>)>,
> = parking_lot::Mutex::new(Vec::new());

#[cfg(test)]
fn reached_held(pad: &gstreamer::Pad) {
    let reached = {
        let mut held = PUSH_HELD.lock();
        held.iter()
            .position(|(at, _)| at == pad)
            .map(|index| held.remove(index).1)
    };
    if let Some(reached) = reached {
        let _ = reached.send(());
    }
}

/// Put the old secondary's link back; only a link that succeeded is restored.
fn relink(old: Option<&gstreamer::Pad>, sink: &gstreamer::Pad) -> Restoration {
    #[cfg(test)]
    if crate::engine::composition::relink_refused(sink) {
        return Restoration::NotRestored(
            "composition secondary link not restored: injected relink refusal".into(),
        );
    }
    match old.map(|old| old.link(sink)) {
        Some(Err(error)) => {
            Restoration::NotRestored(format!("composition secondary link not restored: {error}"))
        }
        Some(Ok(_)) | None => Restoration::Restored,
    }
}
