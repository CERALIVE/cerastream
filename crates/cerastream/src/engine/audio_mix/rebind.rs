//! `switch-audio` with `input_id`: re-bind one running mix leg to another capture,
//! keeping the leg's id, gain, mute, delay and tracks.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, PoisonError};
use std::time::{Duration, Instant};

use cerastream_core::sources::{DeviceKind, DeviceRegistry};
use cerastream_ipc::constants::AUDIO_SILENCE_INPUT_ID;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::{
    AudioInputConfig, MediaClass, SwitchAudioParams, SwitchAudioResult,
};
use gst::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;

use super::super::capture_resilience::StartOrigin;
use super::super::{Engine, Inner, AUDIO_DELAY_ELEMENT, PROGRAM_LEVEL_ELEMENT};
use super::graph::{self, Capture, CaptureOpen};
use super::{element, invalid, source_pad, track_name, ProgramAudioMix};

/// How long the old capture may take to finish the buffer it is pushing into the leg.
const SWAP_IDLE_TIMEOUT: Duration = Duration::from_secs(1);

impl Engine {
    pub(crate) async fn rebind_audio_leg(
        &self,
        leg: String,
        params: SwitchAudioParams,
    ) -> Result<SwitchAudioResult, EngineError> {
        let mode = params.mode.unwrap_or_default();
        let target = params.audio_input_id;
        let (mix, pipeline) = self.running_mix()?;
        let turn = Arc::clone(&mix.rebinding).lock_owned().await;
        let (index, current, open) = {
            let graph = mix.graph.lock();
            let index = graph
                .legs
                .iter()
                .position(|candidate| candidate.input_id == leg)
                .ok_or_else(|| EngineError::AudioDeviceNotFound(leg.clone()))?;
            let current = graph.legs[index].bound.clone();
            (index, current, graph.captures.contains_key(&target))
        };
        if current != target {
            if !open && target != AUDIO_SILENCE_INPUT_ID && !self.lists_audio_device(&target) {
                return Err(EngineError::AudioDeviceNotFound(target));
            }
            let job = Rebind {
                mix,
                pipeline,
                inner: Arc::clone(&self.inner),
                registry: self.device_registry(),
                index,
                leg: leg.clone(),
                key: target.clone(),
            };
            // The job owns its turn and saves its own binding: a client that disconnects
            // drops this future, and must not leave a half-applied re-bind behind.
            tokio::task::spawn_blocking(move || {
                let _turn = turn;
                job.run()
            })
            .await
            .map_err(|error| EngineError::Internal(format!("audio re-bind task: {error}")))??;
            self.publish(Event::Switch {
                seq: 0,
                active_input: leg.clone(),
                mode,
                reason: Some("manual".to_string()),
                media_class: Some(MediaClass::Audio),
            });
        }
        Ok(SwitchAudioResult {
            active_audio_input: leg,
            mode,
            bound_device: Some(target),
        })
    }

    fn running_mix(&self) -> Result<(ProgramAudioMix, gst::Pipeline), EngineError> {
        let inner = self.inner.lock();
        inner
            .session
            .as_ref()
            .and_then(|session| Some((session.audio_mix.clone()?, session.pipeline.clone())))
            .ok_or_else(|| invalid("audio-mix-inactive"))
    }

    fn lists_audio_device(&self, id: &str) -> bool {
        self.device_registry_guard()
            .list()
            .iter()
            .any(|device| device.kind == DeviceKind::Audio && device.id == id)
    }
}

fn bind(input: &mut AudioInputConfig, key: &str) {
    let silent = key == AUDIO_SILENCE_INPUT_ID;
    input.silent = silent.then_some(true);
    input.device = (!silent && key != input.input_id).then(|| key.to_string());
}

struct Rebind {
    mix: ProgramAudioMix,
    pipeline: gst::Pipeline,
    inner: Arc<Mutex<Inner>>,
    registry: Arc<std::sync::Mutex<DeviceRegistry>>,
    index: usize,
    leg: String,
    key: String,
}

impl Rebind {
    fn run(self) -> Result<(), EngineError> {
        if !self.running(&self.inner.lock()) {
            return Err(invalid("audio-mix-inactive"));
        }
        let opened = self.open_target()?;
        let swapped = self.mix.swap(&self.pipeline, self.index, &self.key);
        let running = self.save(swapped.is_ok());
        self.mix.release_unread(&self.pipeline);
        if !running {
            // Stop raced the open: what this job added may have missed the NULL transition.
            let added = opened
                .then(|| self.mix.graph.lock().captures.remove(&self.key))
                .flatten();
            if let Some(capture) = added {
                graph::release(&self.pipeline, capture);
            }
            return Err(invalid("audio-mix-inactive"));
        }
        let (from, boundary, tracks) = swapped?;
        if from == AUDIO_SILENCE_INPUT_ID {
            return Ok(());
        }
        drain(&self.pipeline, self.index, &tracks, boundary)
    }

    fn running(&self, inner: &Inner) -> bool {
        inner
            .session
            .as_ref()
            .and_then(|session| session.audio_mix.as_ref())
            .is_some_and(|running| Arc::ptr_eq(&running.graph, &self.mix.graph))
    }

    /// Whether this job opened the target, rather than joining a capture already open.
    fn open_target(&self) -> Result<bool, EngineError> {
        if self.mix.graph.lock().captures.contains_key(&self.key) {
            return Ok(false);
        }
        let capture = self
            .mix
            .open_live(&self.pipeline, &self.key, &self.registry)?;
        self.mix
            .graph
            .lock()
            .captures
            .insert(self.key.clone(), capture);
        Ok(true)
    }

    /// Keep a swapped binding for rebuilds and reconnects; `false` once this mix stopped.
    fn save(&self, swapped: bool) -> bool {
        let mut inner = self.inner.lock();
        let running = self.running(&inner);
        if running && swapped {
            let Inner {
                current_params,
                intent,
                ..
            } = &mut *inner;
            for saved in [current_params.as_mut(), intent.intended.as_mut()]
                .into_iter()
                .flatten()
            {
                let inputs = saved.audio.as_mut().and_then(|audio| audio.inputs.as_mut());
                let input = inputs
                    .and_then(|inputs| inputs.iter_mut().find(|input| input.input_id == self.leg));
                if let Some(input) = input {
                    bind(input, &self.key);
                }
            }
        }
        running
    }
}

impl ProgramAudioMix {
    /// Close each capture no leg reads: the previous one, or a new one after a failed swap.
    fn release_unread(&self, pipeline: &gst::Pipeline) {
        let unread: Vec<Capture> = {
            let mut graph = self.graph.lock();
            let keys: Vec<String> = graph
                .captures
                .keys()
                .filter(|capture| {
                    capture.as_str() != "embedded"
                        && !graph.legs.iter().any(|leg| &leg.bound == *capture)
                })
                .cloned()
                .collect();
            keys.iter()
                .filter_map(|capture| graph.captures.remove(capture))
                .collect()
        };
        for capture in unread {
            graph::release(pipeline, capture);
        }
    }

    fn open_live(
        &self,
        pipeline: &gst::Pipeline,
        key: &str,
        registry: &std::sync::Mutex<DeviceRegistry>,
    ) -> Result<Capture, EngineError> {
        let serial = {
            let mut graph = self.graph.lock();
            graph.next_serial += 1;
            graph.next_serial - 1
        };
        let before = pipeline.children();
        let open = CaptureOpen {
            pipeline,
            backend: self.backend,
            origin: StartOrigin::Operator,
            factory: &self.factory,
        };
        let opened = open
            .capture(key, serial, registry)
            .and_then(|capture| graph::start(&capture.tee).map(|()| capture));
        if opened.is_err() {
            for added in pipeline
                .children()
                .into_iter()
                .filter(|child| !before.contains(child))
            {
                if added.set_state(gst::State::Null).is_err() || pipeline.remove(&added).is_err() {
                    cerastream_core::jlog!(Error, "failed audio capture left {}", added.name());
                }
            }
        }
        opened
    }

    /// Move leg `index` onto capture `key`. Returns its previous capture, the running time
    /// at which its last buffer from there ends, and the leg's tracks.
    fn swap(
        &self,
        pipeline: &gst::Pipeline,
        index: usize,
        key: &str,
    ) -> Result<(String, u64, Vec<u8>), EngineError> {
        let missing = || EngineError::Internal("re-bound audio leg or capture is missing".into());
        let (old, new, last_end) = {
            let graph = self.graph.lock();
            let leg = graph.legs.get(index).ok_or_else(missing)?;
            let capture = graph.captures.get(key).ok_or_else(missing)?;
            (
                leg.upstream.clone(),
                capture.request_pad()?,
                Arc::clone(&leg.last_end),
            )
        };
        let boundary = idle_swap(&old, &new, &last_end).inspect_err(|_| {
            if let Some(tee) = new.parent_element() {
                tee.release_request_pad(&new);
            }
        })?;
        if let Some(tee) = old.parent_element() {
            tee.release_request_pad(&old);
        }
        let mut graph = self.graph.lock();
        let before = graph::suppressed(&graph.legs);
        let leg = graph.legs.get_mut(index).ok_or_else(missing)?;
        leg.upstream = new;
        let from = std::mem::replace(&mut leg.bound, key.to_string());
        let tracks = leg.tracks.clone();
        let after = graph::suppressed(&graph.legs);
        for &(changed, track) in before.symmetric_difference(&after) {
            let delay = graph::offset_ns(pipeline, &format!("a_in_delay_{changed}"))?;
            let mute = after.contains(&(changed, track));
            graph::mute_at(
                pipeline,
                changed,
                track,
                mute,
                boundary.saturating_add_signed(delay),
            )?;
        }
        Ok((from, boundary, tracks))
    }
}

type PendingSwap = Option<(
    gst::Pad,
    Arc<AtomicU64>,
    mpsc::SyncSender<Result<u64, String>>,
)>;

/// Relink the leg from `old` to `new` while no buffer is in flight on `old`.
fn idle_swap(
    old: &gst::Pad,
    new: &gst::Pad,
    last_end: &Arc<AtomicU64>,
) -> Result<u64, EngineError> {
    let (tx, rx) = mpsc::sync_channel(1);
    let pending: Arc<std::sync::Mutex<PendingSwap>> = Arc::new(std::sync::Mutex::new(Some((
        new.clone(),
        Arc::clone(last_end),
        tx,
    ))));
    let job = Arc::clone(&pending);
    let probe = old.add_probe(gst::PadProbeType::IDLE, move |old, _| {
        let taken = job.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some((new, last_end, tx)) = taken {
            let outcome = relink(old, &new).map(|()| last_end.load(Ordering::Acquire));
            // A dropped receiver already reported the timeout.
            let _ = tx.send(outcome);
        }
        gst::PadProbeReturn::Remove
    });
    let outcome = match rx.recv_timeout(SWAP_IDLE_TIMEOUT) {
        Ok(outcome) => outcome,
        // Taken back before the probe ran, so it never will.
        Err(_)
            if pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .is_some() =>
        {
            if let Some(probe) = probe {
                old.remove_probe(probe);
            }
            Err("the leg's capture never went idle".to_string())
        }
        Err(_) => rx
            .recv()
            .unwrap_or_else(|_| Err("the swap was abandoned".to_string())),
    };
    outcome.map_err(|error| EngineError::Internal(format!("audio leg re-bind: {error}")))
}

fn relink(old: &gst::Pad, new: &gst::Pad) -> Result<(), String> {
    let sink = old
        .peer()
        .ok_or_else(|| "the leg has no capture".to_string())?;
    old.unlink(&sink).map_err(|error| error.to_string())?;
    if let Err(error) = new.link(&sink) {
        if let Err(restore) = old.link(&sink) {
            cerastream_core::jlog!(Error, "audio leg lost its capture: {restore:?}");
        }
        return Err(format!("{error:?}"));
    }
    Ok(())
}

/// Return once the leg's last old sample has passed every encoder input it feeds and the
/// pipeline clock, so a picture switched after the reply follows it. Past the queue bounds
/// whatever of that sample is still queued on the leg is dropped instead.
fn drain(
    pipeline: &gst::Pipeline,
    index: usize,
    tracks: &[u8],
    boundary: u64,
) -> Result<(), EngineError> {
    let leg_delay = graph::offset_ns(pipeline, &format!("a_in_delay_{index}"))?;
    let global = graph::offset_ns(pipeline, AUDIO_DELAY_ELEMENT)?;
    let target = boundary.saturating_add_signed(leg_delay.saturating_add(global));
    let mut queued = 0u64;
    let mut encoders = Vec::with_capacity(tracks.len());
    for &track in tracks {
        let mix_queue = element(pipeline, &format!("a_in_queue_{index}_{track}"))?;
        let level = element(pipeline, &track_name(PROGRAM_LEVEL_ELEMENT, track))?;
        let tail = graph::peer(&graph::sink_pad(&level)?)?.parent_element();
        queued = queued.max(max_queued_ns(&mix_queue) + tail.as_ref().map_or(0, max_queued_ns));
        let delay = element(pipeline, &track_name(AUDIO_DELAY_ELEMENT, track))?;
        encoders.push(graph::peer(&source_pad(&delay)?)?);
    }
    let offsets = u64::try_from(leg_delay.max(0) + global.max(0)).unwrap_or(0);
    let limit = Duration::from_nanos(offsets.saturating_add(queued));
    let deadline = Instant::now() + limit;
    if passed(&encoders, target, deadline) && clock_passed(pipeline, target, deadline) {
        return Ok(());
    }
    cerastream_core::jlog!(
        Warning,
        "audio re-bind of leg {index}: old audio still queued after {limit:?}, dropping it"
    );
    let until = boundary.saturating_add_signed(leg_delay);
    for &track in tracks {
        graph::queue_src(pipeline, index, track)?.add_probe(
            gst::PadProbeType::BUFFER,
            move |pad, info| match info.buffer().and_then(|b| graph::running_span(pad, b)) {
                Some((start, _)) if start < until => gst::PadProbeReturn::Drop,
                _ => gst::PadProbeReturn::Remove,
            },
        );
    }
    Ok(())
}

fn max_queued_ns(queue: &gst::Element) -> u64 {
    if queue.find_property("max-size-time").is_some() {
        queue.property::<u64>("max-size-time")
    } else {
        0
    }
}

fn passed(encoders: &[gst::Pad], target: u64, deadline: Instant) -> bool {
    let (tx, rx) = mpsc::channel();
    let probes: Vec<_> = encoders
        .iter()
        .map(|pad| {
            let (tx, reported) = (tx.clone(), AtomicBool::new(false));
            let probe = pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                let past = info
                    .buffer()
                    .and_then(|buffer| graph::running_span(pad, buffer))
                    .is_some_and(|(_, end)| end >= target);
                if past && !reported.swap(true, Ordering::Relaxed) {
                    // A dropped receiver means the wait already ended.
                    let _ = tx.send(());
                }
                gst::PadProbeReturn::Ok
            });
            (pad, probe)
        })
        .collect();
    let reached = encoders.iter().all(|_| {
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
    });
    for (pad, probe) in probes {
        if let Some(probe) = probe {
            pad.remove_probe(probe);
        }
    }
    reached
}

fn clock_passed(pipeline: &gst::Pipeline, target: u64, deadline: Instant) -> bool {
    let (Some(clock), Some(base)) = (pipeline.clock(), pipeline.base_time()) else {
        return false;
    };
    let at = base + gst::ClockTime::from_nseconds(target);
    let ahead = at.saturating_sub(clock.time());
    if Duration::from_nanos(ahead.nseconds()) > deadline.saturating_duration_since(Instant::now()) {
        return false;
    }
    matches!(
        clock.new_single_shot_id(at).wait().0,
        Ok(_) | Err(gst::ClockError::Early)
    )
}
