//! The mix capture graph: each capture (a device, silence or a network source's
//! embedded audio) opens once per session and feeds a tee; every leg reads one branch.
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, PoisonError, Weak};

use cerastream_core::config::AudioBackend;
use cerastream_core::graph::properties::CheckedPropertyExt;
use cerastream_core::sources::DeviceRegistry;
use cerastream_ipc::constants::AUDIO_SILENCE_INPUT_ID;
use cerastream_ipc::error::EngineError;
use gst::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;

use super::super::audio::{
    build_device_audio_source, make_silence_source, resolve_audio_device, AudioSourceFactory,
    InitialAudio, ProgramAudioBranch, ResolvedAudioDevice,
};
use super::super::capture_resilience::StartOrigin;
use super::super::encode::{link, make, property_error};
use super::{build_embedded_switch, element, named, set_caps, source_pad};

pub(super) struct Capture {
    pub serial: u64,
    pub tee: gst::Element,
    /// What else this capture added to the program, or none for the network source's
    /// embedded audio, which the session keeps until it ends.
    bin: Option<gst::Bin>,
    pub branch: Option<Arc<Mutex<ProgramAudioBranch>>>,
    /// See [`ProgramAudioBranch::device_since`].
    device_since: Arc<AtomicU64>,
}

impl Capture {
    /// Everything this capture owns in the program, downstream first.
    fn elements(&self) -> impl Iterator<Item = &gst::Element> {
        std::iter::once(&self.tee).chain(self.bin.as_ref().map(|bin| bin.upcast_ref()))
    }

    pub(super) fn program_eos(&self, reading: bool) {
        // BaseSrc can wait for its streaming task even to submit EOS. A disconnected
        // capture cannot drain the program, and its owner still brings it to NULL.
        if let Some(bin) = &self.bin {
            if reading {
                bin.set_element_flags(gst::ElementFlags::SOURCE);
            } else {
                bin.unset_element_flags(gst::ElementFlags::SOURCE);
            }
        }
    }

    pub(super) fn request_pad(&self) -> Result<gst::Pad, EngineError> {
        request_branch(&self.tee)
    }

    pub(super) fn branch_to(&self, volume: &gst::Element) -> Result<gst::Pad, EngineError> {
        let pad = self.request_pad()?;
        pad.link(&sink_pad(volume)?)
            .map_err(|e| EngineError::Internal(format!("link audio capture to its leg: {e}")))?;
        Ok(pad)
    }
}

/// A new branch of `tee`, whose capture may be delivering its first events right now. The tee
/// copies the events it kept to a branch, then adds it, and keeps an event only after forwarding
/// it: one that arrives in between reaches the branch by neither way. Without its segment a
/// branch has no running time, and a re-bound leg would stay silent. The next buffer comes
/// behind those events on the same thread, so hand over there whatever the branch missed.
pub(super) fn request_branch(tee: &gst::Element) -> Result<gst::Pad, EngineError> {
    let branch = tee
        .request_pad_simple("src_%u")
        .ok_or_else(|| EngineError::Internal("audio capture tee denied a pad".into()))?;
    let joined = branch.downgrade();
    sink_pad(tee)?.add_probe(gst::PadProbeType::BUFFER, move |sink, _| {
        if let Some(branch) = joined.upgrade() {
            sink.sticky_events_foreach(|event| {
                // An event it has is kept as it is; a branch already released takes none.
                let _ = branch.store_sticky_event(event);
                ControlFlow::Continue(gst::EventForeachAction::Keep)
            });
        }
        gst::PadProbeReturn::Remove
    });
    Ok(branch)
}

pub(super) struct Leg {
    pub input_id: String,
    /// The capture this leg reads: `silence`, `embedded` or a device id.
    pub bound: String,
    pub tracks: Vec<u8>,
    pub upstream: gst::Pad,
    volume: gst::Element,
    delay: gst::Pad,
    /// Running time at which the last buffer this leg took from its capture ends.
    pub last_end: Arc<AtomicU64>,
    out: Arc<Mutex<Out>>,
    /// Running time from which the mix carries this leg only as it is now (its capture, its
    /// mute and its delay).
    pub since: u64,
}

/// What this leg sent to the mix after its delay, whatever that delay was.
#[derive(Default)]
struct Out {
    /// Where its unbroken run so far starts.
    run: u64,
    /// The latest running time it reached.
    end: u64,
}

impl Leg {
    pub(super) fn new(
        input_id: &str,
        bound: String,
        tracks: &[u8],
        upstream: gst::Pad,
        volume: &gst::Element,
        delay: gst::Pad,
        tee: &gst::Element,
    ) -> Result<Self, EngineError> {
        let last_end = Arc::new(AtomicU64::new(0));
        let observed = Arc::clone(&last_end);
        sink_pad(volume)?.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let Some((_, end)) = info.buffer().and_then(|buffer| running_span(pad, buffer)) {
                observed.store(end, Ordering::Release);
            }
            gst::PadProbeReturn::Ok
        });
        let out = Arc::<Mutex<Out>>::default();
        let observed = Arc::clone(&out);
        sink_pad(tee)?.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let Some((start, end)) = info.buffer().and_then(|b| running_span(pad, b)) {
                let mut out = observed.lock();
                // Separate conversion of PCM PTS and duration to integer nanoseconds
                // can make adjacent buffers appear one nanosecond apart.
                if out.end == 0 || start.saturating_sub(out.end) > 1 {
                    out.run = start;
                }
                out.end = out.end.max(end);
            }
            gst::PadProbeReturn::Ok
        });
        Ok(Self {
            input_id: input_id.to_string(),
            bound,
            tracks: tracks.to_vec(),
            upstream,
            volume: volume.clone(),
            delay,
            last_end,
            out,
            since: 0,
        })
    }

    /// Running time by which all this leg has taken so far has reached the mix.
    pub(super) fn settled(&self) -> u64 {
        let taken = self.last_end.load(Ordering::Acquire);
        let queued = self.out.lock().end;
        queued.max(taken.saturating_add_signed(self.delay.offset()))
    }

    fn muted(&self) -> bool {
        self.volume.property("mute")
    }
}

#[derive(Default)]
pub(super) struct MixGraph {
    pub captures: BTreeMap<String, Capture>,
    pub legs: Vec<Leg>,
    /// Never reused, so a reopened device gets fresh element and channel names.
    pub next_serial: u64,
    pub first_live_serial: u64,
    /// Every device capture that may still run, also one on its way out of `captures`.
    open: Vec<Weak<Mutex<ProgramAudioBranch>>>,
}

impl MixGraph {
    pub(super) fn reads_capture(&self, key: &str) -> bool {
        key == "embedded" || self.legs.iter().any(|leg| leg.bound == key)
    }

    pub(super) fn take_live_captures(&mut self) -> Vec<Capture> {
        let serial = self.first_live_serial;
        self.captures
            .extract_if(.., |_, capture| capture.serial >= serial)
            .map(|(_, capture)| capture)
            .collect()
    }

    pub(super) fn insert(&mut self, key: String, capture: Capture) {
        self.open.retain(|branch| branch.strong_count() > 0);
        self.open
            .extend(capture.branch.as_ref().map(Arc::downgrade));
        self.captures.insert(key, capture);
    }

    pub(super) fn open_branches(&self) -> Vec<Arc<Mutex<ProgramAudioBranch>>> {
        self.open.iter().filter_map(Weak::upgrade).collect()
    }

    /// The first leg's card, when it is all Track 1 carried from running time `start` to
    /// `end`: on its device and unmuted all along, beside nothing but silent or muted legs.
    pub(super) fn card_between(&self, start: u64, end: u64) -> Option<String> {
        let first = self.legs.first().filter(|leg| leg.tracks.contains(&1))?;
        let card = first.bound.as_str();
        let device_since = match card {
            "embedded" | AUDIO_SILENCE_INPUT_ID => return None,
            card => self
                .captures
                .get(card)?
                .device_since
                .load(Ordering::Acquire),
        };
        let alone = self
            .legs
            .iter()
            .filter(|leg| leg.tracks.contains(&1))
            .all(|leg| {
                if start < leg.since {
                    return false;
                }
                if leg.bound != card {
                    return leg.bound == AUDIO_SILENCE_INPUT_ID || leg.muted();
                }
                let out = leg.out.lock();
                let device = device_since.saturating_add_signed(leg.delay.offset());
                !leg.muted() && start >= device.max(out.run) && end <= out.end
            });
        alone.then(|| card.to_string())
    }
}

pub(super) struct CaptureOpen<'a> {
    pub pipeline: &'a gst::Pipeline,
    pub backend: AudioBackend,
    pub origin: StartOrigin,
    pub factory: &'a Arc<AudioSourceFactory>,
    pub bound: Option<&'a super::BoundAudio>,
    pub safety: &'a super::AudioSafety,
}

impl CaptureOpen<'_> {
    /// Opens `key` once. A microphone that does not open starts on silence where one that
    /// is not listed would. A verified one has decided that by its own proof.
    pub(super) fn capture(
        &self,
        key: &str,
        serial: u64,
        registry: &std::sync::Mutex<DeviceRegistry>,
        program_eos: bool,
    ) -> Result<Capture, EngineError> {
        let opened = self.open(key, serial, registry, program_eos, InitialAudio::Required);
        let Err(error) = &opened else {
            return opened;
        };
        self.safety.admit()?;
        let microphone = key != "embedded" && key != AUDIO_SILENCE_INPUT_ID;
        if !microphone
            || self.bound.is_some()
            || !self.safety.allows_silence(self.origin, self.backend, key)
        {
            return opened;
        }
        cerastream_core::jlog!(
            Warning,
            "audio mix input '{key}' does not open, on silence until it does: {error}"
        );
        self.open(key, serial, registry, program_eos, InitialAudio::Lost)
    }

    pub(super) fn open(
        &self,
        key: &str,
        serial: u64,
        registry: &std::sync::Mutex<DeviceRegistry>,
        program_eos: bool,
        initial: InitialAudio,
    ) -> Result<Capture, EngineError> {
        let tee = named("tee", &format!("a_cap_tee_{serial}"))?;
        // Between a re-bind's open and its swap the tee has no branch yet.
        tee.set_property_checked("allow-not-linked", true)
            .map_err(property_error)?;
        let mut capture = Capture {
            serial,
            tee,
            bin: (key != "embedded").then(|| {
                let bin = gst::Bin::with_name(&format!("a_cap_{serial}"));
                // Only the mix route owns EOS enrollment, even when an admitted
                // rebuild adds or removes a source child during teardown.
                bin.set_suppressed_flags(gst::ElementFlags::SOURCE);
                bin
            }),
            branch: None,
            device_since: Arc::default(),
        };
        let opened = self.fill(&mut capture, key, registry, program_eos, initial);
        if opened.is_err() {
            discard(self.pipeline, &capture, self.safety);
        }
        opened.map(|()| capture)
    }

    fn fill(
        &self,
        capture: &mut Capture,
        key: &str,
        registry: &std::sync::Mutex<DeviceRegistry>,
        program_eos: bool,
        initial: InitialAudio,
    ) -> Result<(), EngineError> {
        let head = match &capture.bin {
            None => build_embedded_switch(self.pipeline)?,
            Some(bin) => {
                // Build off-pipeline: adding source children changes the bin's SOURCE
                // flag. An open in flight must never enroll itself in Stop's EOS fan-out.
                bin.set_clock(self.pipeline.clock().as_ref())
                    .map_err(|e| EngineError::Internal(format!("audio capture clock: {e}")))?;
                if let Some(base) = self.pipeline.base_time() {
                    bin.set_base_time(base);
                }
                bin.set_start_time(self.pipeline.start_time());
                let head = if key == AUDIO_SILENCE_INPUT_ID {
                    silence(bin)?
                } else {
                    let branch = self.device(bin, key, capture.serial, registry, initial)?;
                    let head = branch.output().clone();
                    capture.device_since = branch.device_since();
                    capture.branch = Some(Arc::new(Mutex::new(branch)));
                    head
                };
                let out = gst::GhostPad::with_target(&source_pad(&head)?)
                    .map_err(|e| EngineError::Internal(format!("audio capture pad: {e}")))?;
                bin.add_pad(&out)
                    .map_err(|e| EngineError::Internal(format!("audio capture pad: {e}")))?;
                capture.program_eos(program_eos);
                self.add(bin.upcast_ref())?;
                bin.clone().upcast()
            }
        };
        self.add(&capture.tee)?;
        link(&head, &capture.tee)
    }

    fn add(&self, element: &gst::Element) -> Result<(), EngineError> {
        self.pipeline
            .add(element)
            .map_err(|e| EngineError::Internal(e.to_string()))
    }

    fn device(
        &self,
        bin: &gst::Bin,
        device: &str,
        serial: u64,
        registry: &std::sync::Mutex<DeviceRegistry>,
        initial: InitialAudio,
    ) -> Result<ProgramAudioBranch, EngineError> {
        let defer = matches!(initial, InitialAudio::Standby);
        if !defer {
            self.safety.admit_device(self.backend, device, device)?;
        }
        if let Some(bound) = self.bound {
            let (resolved, source, initially_lost) =
                bound.source(self.backend, device, self.origin, defer)?;
            return build_device_audio_source(
                bin,
                device,
                &resolved.with_safety(self.safety.clone()),
                source,
                InitialAudio::decided(initially_lost, defer),
                &format!("cerastream-program-audio-{serial}"),
            );
        }
        let (resolved, initially_lost) = {
            let registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
            let resolved =
                resolve_audio_device(self.backend, device, &registry).or_else(|error| {
                    if self.origin == StartOrigin::Internal {
                        Ok(ResolvedAudioDevice::new(self.backend, device, device))
                    } else {
                        Err(error)
                    }
                })?;
            let lost = !matches!(initial, InitialAudio::Required)
                || !registry.list().iter().any(|listed| listed.id == device);
            (resolved, lost)
        };
        build_device_audio_source(
            bin,
            device,
            &resolved.with_safety(self.safety.clone()),
            Arc::clone(self.factory),
            InitialAudio::decided(initially_lost, defer),
            &format!("cerastream-program-audio-{serial}"),
        )
    }
}

fn silence(bin: &gst::Bin) -> Result<gst::Element, EngineError> {
    let source = make_silence_source(bin)?;
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let caps = make("capsfilter")?;
    set_caps(&caps)?;
    bin.add_many([&source, &convert, &resample, &caps])
        .map_err(|e| EngineError::Internal(e.to_string()))?;
    link(&source, &convert)?;
    link(&convert, &resample)?;
    link(&resample, &caps)?;
    Ok(caps)
}

/// Legs reading one capture feed an overlapping track once: the leg whose id is the
/// capture's device (else the first) feeds it and the others are muted there. `rebound`
/// is a leg as it would read that capture.
pub(super) fn suppressed(legs: &[Leg], rebound: Option<(usize, &str)>) -> BTreeSet<(usize, u8)> {
    let mut feeders = BTreeMap::new();
    let mut muted = BTreeSet::new();
    for (index, leg) in legs.iter().enumerate() {
        let bound = match rebound {
            Some((moved, key)) if moved == index => key,
            _ => leg.bound.as_str(),
        };
        for &track in &leg.tracks {
            match feeders.entry((bound, track)) {
                Entry::Vacant(entry) => {
                    entry.insert(index);
                }
                Entry::Occupied(mut entry) if leg.input_id == bound => {
                    muted.insert((entry.insert(index), track));
                }
                Entry::Occupied(_) => {
                    muted.insert((index, track));
                }
            }
        }
    }
    muted
}

/// A mute change on one leg's track pad, waiting for the audio it applies to.
pub(super) struct MuteChange {
    pub queue: gst::Pad,
    pub mixer: gst::Pad,
    pub mute: bool,
    pub delay: i64,
}

impl MuteChange {
    pub(super) fn set(&self) -> Result<(), EngineError> {
        self.mixer
            .set_property_checked("mute", self.mute)
            .map_err(property_error)
    }

    /// Apply from the first buffer whose running time at the leg's queue output reaches
    /// `at`, so a capture change neither drops nor doubles audio there, unless `pending`
    /// was withdrawn by then.
    pub(super) fn arm(&self, at: u64, pending: &Arc<Mutex<bool>>) {
        let (mixer, mute, pending) = (self.mixer.clone(), self.mute, Arc::clone(pending));
        self.queue
            .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                let reached = info
                    .buffer()
                    .and_then(|buffer| running_span(pad, buffer))
                    .is_some_and(|(start, _)| start >= at);
                if !reached {
                    return gst::PadProbeReturn::Ok;
                }
                let pending = pending.lock();
                if *pending {
                    if let Err(error) = mixer.set_property_checked("mute", mute) {
                        cerastream_core::jlog!(Error, "audio mix track mute refused: {error}");
                    }
                }
                gst::PadProbeReturn::Remove
            });
    }
}

/// How the mixer pads change when the legs' captures change from `before` to `after`.
pub(super) fn mute_changes(
    pipeline: &gst::Pipeline,
    before: &BTreeSet<(usize, u8)>,
    after: &BTreeSet<(usize, u8)>,
) -> Result<Vec<MuteChange>, EngineError> {
    before
        .symmetric_difference(after)
        .map(|&(leg, track)| {
            let queue = queue_src(pipeline, leg, track)?;
            Ok(MuteChange {
                mixer: peer(&queue)?,
                queue,
                mute: after.contains(&(leg, track)),
                delay: offset_ns(pipeline, &format!("a_in_delay_{leg}"))?,
            })
        })
        .collect()
}

pub(super) fn mixer_pad(
    pipeline: &gst::Pipeline,
    leg: usize,
    track: u8,
) -> Result<gst::Pad, EngineError> {
    peer(&queue_src(pipeline, leg, track)?)
}

pub(super) fn queue_src(
    pipeline: &gst::Pipeline,
    leg: usize,
    track: u8,
) -> Result<gst::Pad, EngineError> {
    source_pad(&element(pipeline, &format!("a_in_queue_{leg}_{track}"))?)
}

pub(super) fn offset_ns(pipeline: &gst::Pipeline, name: &str) -> Result<i64, EngineError> {
    Ok(source_pad(&element(pipeline, name)?)?.offset())
}

pub(super) fn peer(pad: &gst::Pad) -> Result<gst::Pad, EngineError> {
    pad.peer()
        .ok_or_else(|| EngineError::Internal(format!("{} is not linked", pad.name())))
}

pub(super) fn sink_pad(element: &gst::Element) -> Result<gst::Pad, EngineError> {
    element
        .static_pad("sink")
        .ok_or_else(|| EngineError::Internal(format!("{} has no sink pad", element.name())))
}

/// A buffer's start and end in running time on `pad`, through its sticky segment.
pub(super) fn running_span(pad: &gst::Pad, buffer: &gst::BufferRef) -> Option<(u64, u64)> {
    let start = buffer.pts()?;
    let end = start + buffer.duration().unwrap_or(gst::ClockTime::ZERO);
    let event = pad.sticky_event::<gst::event::Segment>(0)?;
    let segment = event.segment().downcast_ref::<gst::ClockTime>()?;
    Some((
        segment.to_running_time(start)?.nseconds(),
        segment.to_running_time(end)?.nseconds(),
    ))
}

/// Bring a capture opened on a running pipeline up downstream first, so no source
/// pushes into an element that is not yet running; one that does not start is taken out.
pub(super) fn start(
    pipeline: &gst::Pipeline,
    capture: Capture,
    safety: &super::AudioSafety,
) -> Result<Capture, EngineError> {
    let started = capture.elements().try_for_each(|element| {
        safety.admit()?;
        element
            .sync_state_with_parent()
            .map_err(|e| EngineError::Internal(format!("start audio capture: {e}")))
    });
    if started.is_err() {
        discard(pipeline, &capture, safety);
    }
    started.map(|()| capture)
}

/// Take what a failed open added out again, and nothing else.
pub(super) fn discard(pipeline: &gst::Pipeline, capture: &Capture, safety: &super::AudioSafety) {
    for element in capture.elements().filter(|e| e.parent().is_some()) {
        remove(pipeline, element, safety);
    }
}

/// Close a capture no leg reads. Its thread may still be inside a leg behind a stalled
/// encoder, where only Stop frees it, so this waits for that thread before it takes
/// anything Stop takes: an element's state lock, or the branch.
pub(super) fn release(pipeline: &gst::Pipeline, capture: Capture, safety: &super::AudioSafety) {
    park(&capture.tee);
    {
        let mut branch = capture.branch.as_ref().map(|branch| branch.lock());
        for element in capture.elements() {
            element.set_locked_state(true);
        }
        // Downstream first, and all of them before any leaves: the parked thread may have
        // the source waiting behind it, and an unlinked source reports an error.
        for element in capture.elements() {
            // `remove` reports an element that would not stop.
            safety.close(element);
        }
        if let Some(branch) = branch.as_mut() {
            branch.release();
        }
    }
    for element in capture.elements() {
        remove(pipeline, element, safety);
    }
}

/// Hold back what feeds `tee`, once the push it is in has returned.
fn park(tee: &gst::Element) {
    let Some(feed) = tee.static_pad("sink").and_then(|sink| sink.peer()) else {
        return;
    };
    // Inside the bin: stopping the pad's own element frees a thread parked there.
    let target = feed
        .downcast_ref::<gst::GhostPad>()
        .and_then(|ghost| ghost.target());
    let feed = target.unwrap_or(feed);
    let (tx, parked) = mpsc::channel();
    feed.add_probe(
        gst::PadProbeType::IDLE | gst::PadProbeType::BLOCK_DOWNSTREAM,
        move |_, _| {
            // Only the first report is awaited.
            let _ = tx.send(());
            gst::PadProbeReturn::Ok
        },
    );
    // A dropped probe means the pad is gone, and its thread with it.
    let _ = parked.recv();
}

/// Stop `element` and take it out of `pipeline`, state-locked: the pipeline's own state
/// change could otherwise start it again before it leaves, and free it running.
pub(super) fn remove(
    pipeline: &gst::Pipeline,
    element: &gst::Element,
    safety: &super::AudioSafety,
) {
    element.set_locked_state(true);
    if !safety.close(element) || pipeline.remove(element).is_err() {
        cerastream_core::jlog!(
            Error,
            "audio capture element {} did not leave the pipeline",
            element.name()
        );
    }
}

#[cfg(test)]
#[path = "../tests/audio_mix/coverage.rs"]
mod coverage_tests;
