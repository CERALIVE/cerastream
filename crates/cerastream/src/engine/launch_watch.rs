//! Program admission and the proof for one graph. Native calls never run under `state`.
use std::collections::BTreeMap;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cerastream_core::graph::{properties::CheckedPropertyExt, VideoCodec};
use cerastream_ipc::EngineError;
use gst::{glib, prelude::*};
use gstreamer as gst;
use parking_lot::Mutex;

use super::{program_picture::Pictures, Session};

mod admission;
pub(super) mod diagnostics;
mod outcome;
mod posting;
mod progress;
pub(super) use outcome::Outcome;
pub(super) use posting::{pipeline, watch, INPUT_LOST};
pub(super) use progress::{timing, Progress};

fn invalid(detail: &str) -> EngineError {
    EngineError::Internal(format!("program picture: {detail}"))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(super) struct Open(u64);

struct Binding {
    open: Open,
    pad: glib::WeakRef<gst::Pad>,
    children: Vec<glib::WeakRef<gst::Object>>,
}

struct Input {
    progress: Progress,
    failed: Option<String>,
    joining: bool,
    eos_before_send: bool,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) trace: Option<diagnostics::Trace>,
    inputs: BTreeMap<Open, Input>,
    pub(super) ended: bool,
    /// A source outside the selector (notably passthrough) ended this graph.
    pub(super) failed_camera: Option<String>,
    pub(super) retired: bool,
    pub(super) missed: bool,
    pub(super) strict: bool,
    pub(super) due: Option<Instant>,
    pub(super) readers: usize,
    pub(super) changed: BTreeMap<String, super::capture_rebind::source_change::Notice>,
    pub(super) provisional: bool,
    /// The launch has proved itself. Until then a failed camera ends the graph, and a
    /// rollback asks which one it was.
    pub(super) admitted: bool,
    pub(super) selected: Option<Open>,
    pub(super) revision: u64,
    /// A layout's switching graph can change cover without another launch.
    pub(super) layout_revision: Option<u64>,
    pending: bool,
    /// The pictures that passed the switch, and how many of them before the last cut.
    raw: u64,
    cut: u64,
    /// Those since that cut that the camera itself sent. A repeat for a faster output is not one.
    own: u64,
    pub(super) pictures: Pictures,
    pub(super) crossing: Option<Instant>,
    pub(super) switched_at: Option<Instant>,
    pub(super) settling: bool,
    delivery: Option<Arc<cerastream_core::liveness::FrameLiveness>>,
    pub(super) keep_standby: bool,
}

impl State {
    fn sent(&self) -> bool {
        self.pictures.started(0) && self.delivery.as_ref().is_some_and(|link| link.count() > 0)
    }

    /// Snapshot sends at loss posting. A blocked send can finish before the
    /// gate drains the loss, but cannot retroactively protect an empty trial.
    pub(super) fn note_camera_loss(&mut self, open: Option<Open>, source: &str, early: bool) {
        let before = self.keep_standby;
        if self.provisional && !early && self.sent() {
            self.keep_standby = true;
        }
        self.log_loss(open, source, early, before);
    }

    pub(super) fn mux_group(&mut self, bytes: &[u8]) {
        let first = self.trace.is_some() && !self.pictures.started(0);
        self.pictures.group(bytes);
        if first && self.pictures.started(0) {
            self.log_picture("first_mux_picture");
        }
    }

    pub(super) fn has_losses(&self) -> bool {
        !self.changed.is_empty()
            || self
                .inputs
                .values()
                .any(|i| !i.joining && i.failed.is_some())
    }

    pub(super) fn clear(&self) -> bool {
        !self.ended && !self.retired && !self.pending && self.readers == 0 && !self.has_losses()
    }

    pub(super) fn started(&self) -> bool {
        self.clear() && self.pictures.started(self.cut)
    }

    pub(super) fn advancing(&self) -> bool {
        // V - V0 >= (R0 - V0) + 2 is simply V >= R0 + 2. Never
        // reset a partial PES at a cut: it can still consume old credit.
        self.clear()
            && !self.missed
            && self.pictures.advanced(self.cut)
            && (self.selected.is_none() || (self.own >= 2 && self.pictures.count() <= self.raw))
    }

    pub(super) fn failed(&self, open: Open) -> bool {
        self.inputs.get(&open).is_none_or(|i| i.failed.is_some())
    }

    pub(super) fn lost(&self) -> Vec<Open> {
        self.inputs
            .iter()
            .filter_map(|(&k, i)| (!i.joining && i.failed.is_some()).then_some(k))
            .collect()
    }
}

#[derive(Default)]
pub(super) struct Watch {
    patterns: Mutex<Vec<std::sync::Weak<super::pattern::Pattern>>>,
    /// Until the launch's last check, which reads which cameras they opened.
    pub(super) nodes: Mutex<Vec<super::play_state::NodeCamera>>,
    pub(super) state: Mutex<State>,
    bindings: Mutex<Vec<Binding>>,
    cameras: Mutex<BTreeMap<String, Arc<Mutex<Progress>>>>,
    actuator: Mutex<()>,
    tagging: AtomicBool,
    pub(super) observing: AtomicBool,
    /// The new size of the running encoder, until the connection has it.
    resized: Mutex<Option<Pictures>>,
}

pub(super) struct Picture {
    pub(super) patterns: Vec<Arc<super::pattern::Pattern>>,
    pub(super) covered: Option<super::pattern::Covered>,
    pub(super) graph: Arc<Watch>,
    pub(super) removals: super::capture_rebind::Removals,
    #[cfg(test)]
    pub(super) fixture: Option<Arc<AtomicU64>>,
}

impl Picture {
    pub(super) fn add_pattern(
        &mut self,
        id: &'static str,
        pad: &gst::Pad,
        elements: Vec<gst::Element>,
        program: &Arc<Mutex<super::SwitchMetrics>>,
    ) {
        let pattern = super::pattern::Pattern::new(id, pad.clone(), elements, Arc::clone(program));
        self.graph.patterns.lock().push(Arc::downgrade(&pattern));
        self.patterns.push(pattern);
    }

    pub(super) fn bind(pipeline: &gst::Pipeline, codec: VideoCodec) -> Result<Self, EngineError> {
        let graph = watch(pipeline).ok_or_else(|| invalid("missing graph owner"))?;
        super::program_picture::bind(pipeline, codec, &graph)?;
        graph.observing.store(true, Ordering::Release);
        Ok(Self {
            patterns: Vec::new(),
            covered: None,
            graph,
            removals: Default::default(),
            #[cfg(test)]
            fixture: None,
        })
    }

    #[cfg(test)]
    pub(super) fn fixture() -> Self {
        Self::fixture_with_frames(Arc::new(AtomicU64::new(0)))
    }

    #[cfg(test)]
    pub(super) fn fixture_with_frames(frames: Arc<AtomicU64>) -> Self {
        Self {
            patterns: Vec::new(),
            covered: None,
            graph: Arc::default(),
            removals: Default::default(),
            fixture: Some(frames),
        }
    }

    #[cfg(test)]
    pub(super) fn emit(&self, count: u64) {
        self.fixture
            .as_ref()
            .expect("synthetic picture source")
            .fetch_add(count, Ordering::Release);
    }

    pub(super) fn real(&self) -> bool {
        #[cfg(test)]
        {
            self.fixture.is_none()
        }
        #[cfg(not(test))]
        true
    }

    pub(super) fn reserve_start(&self) -> bool {
        let mut proof = self.graph.state.lock();
        if self.real() && !proof.started() {
            return false;
        }
        proof.provisional = false;
        proof.admitted = true;
        true
    }

    pub(super) fn proved(&self, state: &State) -> bool {
        #[cfg(test)]
        if let Some(input) = &self.fixture {
            return input.load(Ordering::Acquire) >= 2;
        }
        state.advancing()
    }
}

impl Watch {
    pub(super) fn armed(&self) -> bool {
        !self.bindings.lock().is_empty()
    }
    pub(super) fn finish(&self) {
        self.tagging.store(false, Ordering::Release);
        self.observing.store(false, Ordering::Release);
    }

    /// Look for a whole keyframe of `size` in what the mux writes from now on.
    pub(super) fn follow(&self, size: (u32, u32)) {
        let video = self.state.lock().pictures.video();
        *self.resized.lock() = Some(Pictures::of_size(video, size));
    }

    pub(super) fn unfollow(&self) {
        *self.resized.lock() = None;
    }

    /// The chunks of the send ring that hold that keyframe, once it is complete.
    pub(super) fn followed(&self) -> Option<(u64, u64)> {
        self.resized.lock().as_ref()?.found()
    }

    /// The mux wrote `bytes`, and the send ring kept them as `chunk`.
    pub(super) fn queued(&self, chunk: Option<u64>, bytes: &[u8]) {
        if let Some(pictures) = self.resized.lock().as_mut() {
            pictures.queued(chunk, bytes);
        }
    }

    pub(super) fn token(&self, pad: &gst::Pad) -> Option<Open> {
        self.bindings
            .lock()
            .iter()
            .find(|b| b.pad.upgrade().as_ref() == Some(pad))
            .map(|b| b.open)
    }

    pub(super) fn forget(&self, pad: &gst::Pad) {
        if let Some(open) = self.token(pad) {
            self.state.lock().inputs.remove(&open);
        }
    }

    /// Take the cameras that failed to open out of the graph's own state changes, so an
    /// unused one cannot stop it playing. [`Session::consume_losses`] then drops them as
    /// any camera lost during a launch. False when none failed, or the selected one did.
    pub(super) fn set_aside_lost(&self) -> bool {
        let (lost, selected) = {
            let state = self.state.lock();
            (state.lost(), state.selected)
        };
        if lost.is_empty() || selected.is_some_and(|open| lost.contains(&open)) {
            return false;
        }
        let elements: Vec<gst::Element> = {
            let bindings = self.bindings.lock();
            let lost = bindings.iter().filter(|b| lost.contains(&b.open));
            lost.flat_map(|b| &b.children)
                .filter_map(|child| child.upgrade()?.downcast().ok())
                .collect()
        };
        elements.iter().all(|element| {
            // One that will not close stays in the graph's own teardown.
            let closed = element.set_state(gst::State::Null).is_ok();
            element.set_locked_state(closed);
            closed
        })
    }

    pub(super) fn commit_open(&self, pad: &gst::Pad, route: &str, device: &str) -> bool {
        let Some(open) = self.token(pad) else {
            return false;
        };
        let mut state = self.state.lock();
        if state.readers != 0
            || state.retired
            || state.changed.contains_key(route)
            || state.changed.contains_key(device)
        {
            return false;
        }
        let Some(input) = state.inputs.get_mut(&open) else {
            return false;
        };
        input.joining = false;
        input.failed.is_none()
    }

    pub(super) fn register(
        self: &Arc<Self>,
        pad: &gst::Pad,
        children: &[gst::Element],
        joining: bool,
    ) -> Result<Open, EngineError> {
        static NEXT: Mutex<u64> = Mutex::new(0);
        let open = {
            let mut n = NEXT.lock();
            *n = n
                .checked_add(1)
                .filter(|n| *n != u64::MAX)
                .ok_or_else(|| invalid("attachment ids exhausted"))?;
            Open(*n)
        };
        let input = Input {
            progress: Progress::default(),
            failed: None,
            joining,
            eos_before_send: false,
        };
        self.state.lock().inputs.insert(open, input);
        {
            let objects = children
                .iter()
                .flat_map(|e| {
                    std::iter::once(e.upcast_ref::<gst::Object>().downgrade()).chain(
                        e.pads()
                            .into_iter()
                            .map(|p| p.upcast_ref::<gst::Object>().downgrade()),
                    )
                })
                .collect();
            let mut bindings = self.bindings.lock();
            bindings.retain(|b| {
                b.pad.upgrade().is_some() || b.children.iter().any(|e| e.upgrade().is_some())
            });
            bindings.push(Binding {
                open,
                pad: pad.downgrade(),
                children: objects,
            });
        }
        if self.tagging.load(Ordering::Acquire) {
            self.stamp(pad, open)?;
        }
        if !children.is_empty() {
            self.observe_input(open, children)?;
        }
        Ok(open)
    }
}

pub(super) struct Selection {
    switch: gst::Element,
    pad: gst::Pad,
    peer: gst::Pad,
    ticket: Option<(Arc<Watch>, Open, u64)>,
}

impl Selection {
    // Audio shares the manual switch contract but never owns a video token.
    pub(super) fn audio(switch: &gst::Element, pad: &gst::Pad) -> Result<Self, EngineError> {
        Ok(Self {
            switch: switch.clone(),
            pad: pad.clone(),
            peer: pad
                .peer()
                .ok_or_else(|| invalid("detached sound selection"))?,
            ticket: None,
        })
    }

    pub(super) fn begin(switch: &gst::Element, pad: &gst::Pad) -> Result<Self, EngineError> {
        let peer = pad.peer().ok_or_else(|| invalid("detached selection"))?;
        let graph = switch
            .parent()
            .and_then(|p| p.downcast::<gst::Pipeline>().ok())
            .and_then(|p| watch(&p));
        let ticket = if let Some(graph) = graph.filter(|w| w.armed()) {
            let open = graph
                .token(pad)
                .ok_or_else(|| invalid("unregistered selection"))?;
            let mut state = graph.state.lock();
            if state.retired || state.failed(open) {
                return Err(invalid("retired selection"));
            }
            state.revision = state
                .revision
                .checked_add(1)
                .ok_or_else(|| invalid("revision exhausted"))?;
            // Only a real replacement of the launch grant starts the spare's
            // short progress check. Losing an off-air leg is not a cut.
            if state.provisional && state.selected.is_some_and(|old| old != open) {
                state.settling = true;
            }
            state.selected = Some(open);
            state.cut = state.raw;
            state.own = 0;
            state.crossing = None;
            state.switched_at = Some(Instant::now());
            state.pending = true;
            let revision = state.revision;
            drop(state);
            Some((graph, open, revision))
        } else {
            None
        };
        Ok(Self {
            switch: switch.clone(),
            pad: pad.clone(),
            peer,
            ticket,
        })
    }

    pub(super) fn apply(&self) -> Result<(), EngineError> {
        let Some((graph, open, revision)) = &self.ticket else {
            return self.write();
        };
        let _actuator = graph.actuator.lock();
        let current = |s: &State| !s.retired && s.revision == *revision && !s.failed(*open);
        if !current(&graph.state.lock()) {
            return Err(invalid("superseded selection"));
        }
        let result = self.write();
        let mut state = graph.state.lock();
        if let Some(t) = &state.trace {
            cerastream_core::jlog!(
                Info,
                "launch.stage {t} stage=selection_readback selected={open:?} result={}",
                result.is_ok()
            );
        }
        if !current(&state) {
            return Err(invalid("selection changed during actuation"));
        }
        state.pending = false;
        if result.is_err() {
            state.selected = None;
            state.ended = true;
        }
        result
    }

    fn write(&self) -> Result<(), EngineError> {
        self.switch
            .set_property_checked("active-pad", &self.pad)
            .map_err(super::encode::property_error)?;
        let readable = |name: &str| {
            self.switch
                .find_property(name)
                .is_some_and(|s| s.flags().contains(glib::ParamFlags::READABLE))
        };
        if !readable("active-pad")
            || !readable("auto-switch")
            || self
                .switch
                .property_value("active-pad")
                .get::<Option<gst::Pad>>()
                .ok()
                .flatten()
                .as_ref()
                != Some(&self.pad)
            || self.switch.property_value("auto-switch").get::<bool>().ok() != Some(false)
            || self.pad.parent_element().as_ref() != Some(&self.switch)
            || self.pad.peer().as_ref() != Some(&self.peer)
        {
            return Err(invalid("manual selection readback failed"));
        }
        Ok(())
    }
}

impl Session {
    pub(super) fn arm_picture(
        &self,
        strict: bool,
    ) -> Result<Option<super::play_state::LaunchPads>, EngineError> {
        let video = self.arm_video(strict)?;
        let mut audio = Vec::new();
        if let Some(branch) = &self.audio {
            audio.push(branch.lock().launch_pad());
        }
        if let Some(mix) = &self.audio_mix {
            for (_, branch) in mix.device_branches() {
                audio.push(branch.lock().launch_pad());
            }
        }
        Ok((video.is_some() || !audio.is_empty())
            .then_some(super::play_state::LaunchPads { video, audio }))
    }

    fn arm_video(&self, strict: bool) -> Result<Option<(gst::Element, gst::Pad)>, EngineError> {
        if !self.picture.real() && self.legs.is_empty() {
            return Ok(None);
        }
        let graph = &self.picture.graph;
        super::program_map::install(self);
        super::program_clock::install(self);
        {
            let mut s = graph.state.lock();
            s.strict = strict;
            s.provisional = true;
            s.delivery = Some(Arc::clone(&self.liveness));
            s.settling = self.rebind.is_some()
                && self.switch.is_some()
                && self.active == super::STANDBY_LEG_ID;
        }
        let Some(switch) = &self.switch else {
            return Ok(None);
        };
        graph.tagging.store(true, Ordering::Release);
        for leg in &self.legs {
            graph.register(&leg.sink_pad, &leg.elements, false)?;
        }
        // A test picture starts once the graph plays; a camera is selected before that.
        let initial = match self.pattern(&self.active) {
            Some(_) => super::STANDBY_LEG_ID,
            None => &self.active,
        };
        let pad = self
            .leg_pad(initial)
            .ok_or_else(|| invalid("no selected pad"))?;
        Ok(Some((switch.clone(), pad.clone())))
    }
}
