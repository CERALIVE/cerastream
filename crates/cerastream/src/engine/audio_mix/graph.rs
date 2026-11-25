//! The mix capture graph: each capture (a device, silence or a network source's
//! embedded audio) opens once per session and feeds a tee; every leg reads one branch.
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, PoisonError};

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
    ProgramAudioBranch, ResolvedAudioDevice,
};
use super::super::capture_resilience::StartOrigin;
use super::super::encode::{link, make, property_error};
use super::{build_embedded_switch, element, named, set_caps, source_pad};

pub(super) struct Capture {
    pub serial: u64,
    pub tee: gst::Element,
    pub branch: Option<Arc<Mutex<ProgramAudioBranch>>>,
}

impl Capture {
    pub(super) fn request_pad(&self) -> Result<gst::Pad, EngineError> {
        self.tee
            .request_pad_simple("src_%u")
            .ok_or_else(|| EngineError::Internal("audio capture tee denied a pad".into()))
    }

    pub(super) fn branch_to(&self, volume: &gst::Element) -> Result<gst::Pad, EngineError> {
        let pad = self.request_pad()?;
        pad.link(&sink_pad(volume)?)
            .map_err(|e| EngineError::Internal(format!("link audio capture to its leg: {e}")))?;
        Ok(pad)
    }
}

pub(super) struct Leg {
    pub input_id: String,
    /// The capture this leg reads: `silence`, `embedded` or a device id.
    pub bound: String,
    pub tracks: Vec<u8>,
    pub upstream: gst::Pad,
    /// Running time at which the last buffer this leg took from its capture ends.
    pub last_end: Arc<AtomicU64>,
    /// Latest running time this leg's audio reaches after its delay, whatever that delay was.
    pub out_end: Arc<AtomicU64>,
    /// Running time from which the mix carries only this binding's audio from this leg.
    pub since: u64,
}

impl Leg {
    pub(super) fn new(
        input_id: &str,
        bound: String,
        tracks: &[u8],
        upstream: gst::Pad,
        volume: &gst::Element,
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
        let out_end = Arc::new(AtomicU64::new(0));
        let observed = Arc::clone(&out_end);
        sink_pad(tee)?.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let Some((_, end)) = info.buffer().and_then(|buffer| running_span(pad, buffer)) {
                observed.fetch_max(end, Ordering::AcqRel);
            }
            gst::PadProbeReturn::Ok
        });
        Ok(Self {
            input_id: input_id.to_string(),
            bound,
            tracks: tracks.to_vec(),
            upstream,
            last_end,
            out_end,
            since: 0,
        })
    }
}

#[derive(Default)]
pub(super) struct MixGraph {
    pub captures: BTreeMap<String, Capture>,
    pub legs: Vec<Leg>,
    /// Never reused, so a reopened device gets fresh element and channel names.
    pub next_serial: u64,
}

impl MixGraph {
    /// The card the first leg carried into Track 1 from running time `start` on.
    pub(super) fn card_at(&self, start: u64) -> Option<String> {
        let leg = self.legs.first()?;
        let card = leg.bound != "embedded" && leg.bound != AUDIO_SILENCE_INPUT_ID;
        (card && leg.tracks.contains(&1) && start >= leg.since).then(|| leg.bound.clone())
    }
}

pub(super) struct CaptureOpen<'a> {
    pub pipeline: &'a gst::Pipeline,
    pub backend: AudioBackend,
    pub origin: StartOrigin,
    pub factory: &'a Arc<AudioSourceFactory>,
}

impl CaptureOpen<'_> {
    pub(super) fn capture(
        &self,
        key: &str,
        serial: u64,
        registry: &std::sync::Mutex<DeviceRegistry>,
    ) -> Result<Capture, EngineError> {
        let (head, branch) = match key {
            AUDIO_SILENCE_INPUT_ID => (self.silence()?, None),
            "embedded" => (build_embedded_switch(self.pipeline)?, None),
            device => {
                let branch = self.device(device, serial, registry)?;
                (branch.output().clone(), Some(Arc::new(Mutex::new(branch))))
            }
        };
        let tee = named("tee", &format!("a_cap_tee_{serial}"))?;
        // Between a re-bind's open and its swap the tee has no branch yet.
        tee.set_property_checked("allow-not-linked", true)
            .map_err(property_error)?;
        self.pipeline
            .add(&tee)
            .map_err(|e| EngineError::Internal(e.to_string()))?;
        link(&head, &tee)?;
        Ok(Capture {
            serial,
            tee,
            branch,
        })
    }

    fn device(
        &self,
        device: &str,
        serial: u64,
        registry: &std::sync::Mutex<DeviceRegistry>,
    ) -> Result<ProgramAudioBranch, EngineError> {
        let (resolved, lost) = {
            let registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
            let resolved =
                resolve_audio_device(self.backend, device, &registry).or_else(|error| {
                    if self.origin == StartOrigin::Internal {
                        Ok(ResolvedAudioDevice::new(self.backend, device, device))
                    } else {
                        Err(error)
                    }
                })?;
            let lost = !registry.list().iter().any(|listed| listed.id == device);
            (resolved, lost)
        };
        build_device_audio_source(
            self.pipeline,
            device,
            &resolved,
            Arc::clone(self.factory),
            lost,
            &format!("cerastream-program-audio-{serial}"),
        )
    }

    fn silence(&self) -> Result<gst::Element, EngineError> {
        let source = make_silence_source()?;
        // Opened on a live pipeline it stamps from the current running time, not from zero.
        if let Some(now) = self.pipeline.current_running_time() {
            source
                .set_property_checked(
                    "timestamp-offset",
                    i64::try_from(now.nseconds()).unwrap_or(i64::MAX),
                )
                .map_err(property_error)?;
        }
        let convert = make("audioconvert")?;
        let resample = make("audioresample")?;
        let caps = make("capsfilter")?;
        set_caps(&caps)?;
        self.pipeline
            .add_many([&source, &convert, &resample, &caps])
            .map_err(|e| EngineError::Internal(e.to_string()))?;
        link(&source, &convert)?;
        link(&convert, &resample)?;
        link(&resample, &caps)?;
        Ok(caps)
    }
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

/// Every element feeding `tee`, the tee first and the sources last.
fn upstream_of(tee: &gst::Element) -> Vec<gst::Element> {
    let mut found = vec![tee.clone()];
    let mut next = 0;
    while let Some(element) = found.get(next).cloned() {
        next += 1;
        for pad in element.sink_pads() {
            if let Some(parent) = pad.peer().and_then(|peer| peer.parent_element()) {
                if !found.contains(&parent) {
                    found.push(parent);
                }
            }
        }
    }
    found
}

/// Bring a capture opened on a running pipeline up downstream first, so no source
/// pushes into an element that is not yet running.
pub(super) fn start(tee: &gst::Element) -> Result<(), EngineError> {
    for element in upstream_of(tee) {
        element
            .sync_state_with_parent()
            .map_err(|e| EngineError::Internal(format!("start audio capture: {e}")))?;
    }
    Ok(())
}

/// Close a capture no leg reads. Its thread may still be inside a leg behind a stalled
/// encoder, where only Stop frees it, so this waits for that thread before it takes
/// anything Stop takes: an element's state lock, or the branch.
pub(super) fn release(pipeline: &gst::Pipeline, capture: Capture) {
    park(&capture.tee);
    let elements = upstream_of(&capture.tee);
    {
        let mut branch = capture.branch.as_ref().map(|branch| branch.lock());
        for element in &elements {
            element.set_locked_state(true);
        }
        // Downstream first, and all of them before any leaves: the parked thread may have
        // the source waiting behind it, and an unlinked source reports an error.
        for element in &elements {
            // `remove` reports an element that would not stop.
            let _ = element.set_state(gst::State::Null);
        }
        if let Some(branch) = branch.as_mut() {
            branch.release();
        }
    }
    for element in &elements {
        remove(pipeline, element);
    }
}

/// Hold back what feeds `tee`, once the push it is in has returned.
fn park(tee: &gst::Element) {
    let Some(feed) = tee.static_pad("sink").and_then(|sink| sink.peer()) else {
        return;
    };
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
pub(super) fn remove(pipeline: &gst::Pipeline, element: &gst::Element) {
    element.set_locked_state(true);
    if element.set_state(gst::State::Null).is_err() || pipeline.remove(element).is_err() {
        cerastream_core::jlog!(
            Error,
            "audio capture element {} did not leave the pipeline",
            element.name()
        );
    }
}
