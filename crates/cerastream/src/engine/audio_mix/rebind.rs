//! `switch-audio` with `input_id`: re-bind one running mix leg to another capture,
//! keeping the leg's id, gain, mute, delay and tracks.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use cerastream_core::sources::{DeviceKind, DeviceRegistry};
use cerastream_ipc::constants::AUDIO_SILENCE_INPUT_ID;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::{
    AudioInputConfig, InputMode, MediaClass, SwitchAudioParams, SwitchAudioResult,
};
use cerastream_ipc::EventBus;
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
        let (mix, pipeline) = {
            let inner = self.inner.lock();
            let (session, mix) = inner
                .running_mix()
                .ok_or_else(|| invalid("audio-mix-inactive"))?;
            (mix.clone(), session.pipeline.clone())
        };
        let turn = Arc::clone(&mix.rebinding).lock_owned().await;
        match self.planned(&mix, &leg, &target) {
            Ok(Some(index)) => {
                let job = Rebind {
                    mix,
                    pipeline,
                    inner: Arc::clone(&self.inner),
                    bus: Arc::clone(&self.bus),
                    registry: self.device_registry(),
                    index,
                    leg: leg.clone(),
                    key: target.clone(),
                    mode,
                };
                // The job owns its turn, saves its own binding and answers for itself: a
                // client that disconnects drops this future, and must leave neither a
                // half-applied re-bind nor one nobody heard of.
                tokio::task::spawn_blocking(move || job.run(turn))
                    .await
                    .map_err(|error| EngineError::Internal(format!("audio re-bind task: {error}")))?
                    .give()?;
            }
            planned => {
                // Stop may have retired the mix while this request waited its turn.
                if !owns_graph(&self.inner.lock(), &mix) {
                    return Err(invalid("audio-mix-inactive"));
                }
                planned?;
            }
        }
        Ok(SwitchAudioResult {
            active_audio_input: leg,
            mode,
            bound_device: Some(target),
        })
    }

    /// The index of the leg to move onto `target`, or none when it already reads it.
    fn planned(
        &self,
        mix: &ProgramAudioMix,
        leg: &str,
        target: &str,
    ) -> Result<Option<usize>, EngineError> {
        let (index, open) = {
            let graph = mix.graph.lock();
            let index = graph
                .legs
                .iter()
                .position(|candidate| candidate.input_id == leg)
                .ok_or_else(|| EngineError::AudioDeviceNotFound(leg.to_string()))?;
            if graph.legs[index].bound == target {
                return Ok(None);
            }
            (index, graph.captures.contains_key(target))
        };
        if open || target == AUDIO_SILENCE_INPUT_ID || self.lists_audio_device(target) {
            Ok(Some(index))
        } else {
            Err(EngineError::AudioDeviceNotFound(target.to_string()))
        }
    }

    fn lists_audio_device(&self, id: &str) -> bool {
        self.device_registry_guard()
            .list()
            .iter()
            .any(|device| device.kind == DeviceKind::Audio && device.id == id)
    }
}

/// Whether the running session still owns this mix.
fn owns_graph(inner: &Inner, mix: &ProgramAudioMix) -> bool {
    inner
        .running_mix()
        .is_some_and(|(_, running)| Arc::ptr_eq(&running.graph, &mix.graph))
}

/// A finished re-bind's answer. Dropped unread, because the client went away, it still
/// tells everyone else.
struct Answer {
    mix: ProgramAudioMix,
    inner: Arc<Mutex<Inner>>,
    bus: Arc<OnceLock<EventBus>>,
    leg: String,
    mode: InputMode,
    outcome: Option<Result<(), EngineError>>,
}

impl Answer {
    fn give(mut self) -> Result<(), EngineError> {
        self.assemble()
    }

    /// Every wait is over. Held through the event, so it and the reply belong to the
    /// session that still owns the mix, or Stop came first and neither is sent.
    fn assemble(&mut self) -> Result<(), EngineError> {
        let Some(outcome) = self.outcome.take() else {
            return Ok(());
        };
        let inner = self.inner.lock();
        if !owns_graph(&inner, &self.mix) {
            return Err(invalid("audio-mix-inactive"));
        }
        outcome?;
        if let Some(bus) = self.bus.get() {
            bus.publish(Event::Switch {
                seq: 0,
                active_input: self.leg.clone(),
                mode: self.mode,
                reason: Some("manual".to_string()),
                media_class: Some(MediaClass::Audio),
            });
        }
        Ok(())
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        // Nobody is left to read a refusal.
        let _ = self.assemble();
        #[cfg(test)]
        self.mix.reach("answered");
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
    bus: Arc<OnceLock<EventBus>>,
    registry: Arc<std::sync::Mutex<DeviceRegistry>>,
    index: usize,
    leg: String,
    key: String,
    mode: InputMode,
}

impl Rebind {
    fn run(self, turn: tokio::sync::OwnedMutexGuard<()>) -> Answer {
        let outcome = self.apply(turn);
        Answer {
            mix: self.mix,
            inner: self.inner,
            bus: self.bus,
            leg: self.leg,
            mode: self.mode,
            outcome: Some(outcome),
        }
    }

    fn apply(&self, turn: tokio::sync::OwnedMutexGuard<()>) -> Result<(), EngineError> {
        if !owns_graph(&self.inner.lock(), &self.mix) {
            return Err(invalid("audio-mix-inactive"));
        }
        let opened = self.open_target()?;
        #[cfg(test)]
        self.mix.reach("opened");
        let result = self
            .mix
            .swap(&self.pipeline, self.index, &self.key)
            .and_then(|swapped| {
                #[cfg(test)]
                self.mix.reach("swapped");
                if self.save() {
                    self.settle(swapped)
                } else {
                    Err(invalid("audio-mix-inactive"))
                }
            });
        let running = owns_graph(&self.inner.lock(), &self.mix);
        let unread = if running {
            self.mix.take_unread()
        } else {
            // Stop raced the open: what this job added may have missed the NULL transition.
            opened
                .then(|| self.mix.graph.lock().captures.remove(&self.key))
                .flatten()
                .into_iter()
                .collect()
        };
        #[cfg(test)]
        self.mix.reach("closing");
        let pipeline = self.pipeline.clone();
        let close = move || {
            for capture in unread {
                graph::release(&pipeline, capture);
            }
            drop(turn);
        };
        if result.is_ok() || !running {
            close();
        } else {
            // A capture refused behind a stalled encoder closes when its thread returns;
            // the refusal does not wait for it, the turn does.
            tokio::task::spawn_blocking(close);
        }
        result
    }

    /// Wait for the previous audio to leave the encoder inputs, else put the leg back.
    fn settle(&self, swapped: Swapped) -> Result<(), EngineError> {
        if swapped.from == AUDIO_SILENCE_INPUT_ID {
            return Ok(());
        }
        #[cfg(test)]
        self.mix.reach("draining");
        let drained = drain(&self.pipeline, self.index, &swapped.tracks, swapped.out_end);
        #[cfg(test)]
        self.mix.reach("drained");
        // Held through the restore and its saved binding: Stop comes before both or after.
        let mut inner = self.inner.lock();
        if drained.is_ok() || !owns_graph(&inner, &self.mix) {
            return drained;
        }
        let from = swapped.from.clone();
        self.mix.restore(&self.pipeline, self.index, swapped)?;
        self.keep(&mut inner, &from);
        drained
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

    /// Keep the leg's new binding; `false` once this mix stopped.
    fn save(&self) -> bool {
        let mut inner = self.inner.lock();
        let running = owns_graph(&inner, &self.mix);
        if running {
            self.keep(&mut inner, &self.key);
        }
        running
    }

    /// Keep the leg bound to `key` for rebuilds and reconnects.
    fn keep(&self, inner: &mut Inner, key: &str) {
        for saved in [
            inner.current_params.as_mut(),
            inner.intent.intended.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            let inputs = saved.audio.as_mut().and_then(|audio| audio.inputs.as_mut());
            let input = inputs
                .and_then(|inputs| inputs.iter_mut().find(|input| input.input_id == self.leg));
            if let Some(input) = input {
                bind(input, key);
            }
        }
    }
}

/// What a swap replaced, for the drain and for putting it back.
struct Swapped {
    from: String,
    /// Running time the leg's previous audio reaches after its delay.
    out_end: u64,
    tracks: Vec<u8>,
    /// Whether the mutes the swap armed still apply.
    pending: Arc<Mutex<bool>>,
}

impl ProgramAudioMix {
    /// The captures no leg reads: the previous one, or a new one after a failed re-bind.
    fn take_unread(&self) -> Vec<Capture> {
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
    }

    /// Put leg `index` back on the capture it left, at once: behind a stalled encoder no
    /// idle point may ever come.
    fn restore(
        &self,
        pipeline: &gst::Pipeline,
        index: usize,
        swapped: Swapped,
    ) -> Result<(), EngineError> {
        let mut graph = self.graph.lock();
        *swapped.pending.lock() = false;
        let before = graph::suppressed(&graph.legs, None);
        let after = graph::suppressed(&graph.legs, Some((index, &swapped.from)));
        let changes = graph::mute_changes(pipeline, &before, &after)?;
        let (leg, capture) = graph
            .legs
            .get(index)
            .zip(graph.captures.get(&swapped.from))
            .ok_or_else(missing)?;
        let (current, pad) = (leg.upstream.clone(), capture.request_pad()?);
        // Muted before it joins, unmuted only once it left: never two feeds on one track.
        for change in changes.iter().filter(|change| change.mute) {
            change.set()?;
        }
        if let Err(error) = relink(&current, &pad) {
            release_branch(&pad);
            return Err(EngineError::Internal(format!("audio leg restore: {error}")));
        }
        release_branch(&current);
        for change in changes.iter().filter(|change| !change.mute) {
            change.set()?;
        }
        let leg = graph.legs.get_mut(index).ok_or_else(missing)?;
        leg.upstream = pad;
        leg.bound = swapped.from;
        // A buffer of the refused capture may still be on its way in, so no level names
        // this leg's card until the next re-bind.
        leg.since = u64::MAX;
        Ok(())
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
                graph::remove(pipeline, &added);
            }
        }
        opened
    }

    /// Move leg `index` onto capture `key`, gated until the mutes it changes are armed.
    fn swap(
        &self,
        pipeline: &gst::Pipeline,
        index: usize,
        key: &str,
    ) -> Result<Swapped, EngineError> {
        let (old, new, ends, changes) = {
            let graph = self.graph.lock();
            let (leg, capture) = graph
                .legs
                .get(index)
                .zip(graph.captures.get(key))
                .ok_or_else(missing)?;
            let before = graph::suppressed(&graph.legs, None);
            let after = graph::suppressed(&graph.legs, Some((index, key)));
            (
                leg.upstream.clone(),
                capture.request_pad()?,
                (Arc::clone(&leg.last_end), Arc::clone(&leg.out_end)),
                graph::mute_changes(pipeline, &before, &after)?,
            )
        };
        let open_at = gate(&new);
        let (boundary, out_end) =
            idle_swap(&old, &new, ends).inspect_err(|_| release_branch(&new))?;
        release_branch(&old);
        let mut graph = self.graph.lock();
        let leg = graph.legs.get_mut(index).ok_or_else(missing)?;
        leg.upstream = new;
        leg.since = out_end;
        let from = std::mem::replace(&mut leg.bound, key.to_string());
        let tracks = leg.tracks.clone();
        let pending = Arc::new(Mutex::new(true));
        for change in &changes {
            change.arm(boundary.saturating_add_signed(change.delay), &pending);
        }
        open_at.store(boundary, Ordering::Release);
        Ok(Swapped {
            from,
            out_end,
            tracks,
            pending,
        })
    }
}

fn missing() -> EngineError {
    EngineError::Internal("re-bound audio leg or capture is missing".into())
}

fn release_branch(branch: &gst::Pad) {
    if let Some(tee) = branch.parent_element() {
        tee.release_request_pad(branch);
    }
}

/// Drop what the joining capture delivers on this branch until its `open_at` is set, then
/// from its first buffer starting there. The capture's other branches never wait.
fn gate(branch: &gst::Pad) -> Arc<AtomicU64> {
    let open_at = Arc::new(AtomicU64::new(u64::MAX));
    let closed = Arc::clone(&open_at);
    branch.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        match info.buffer().and_then(|b| graph::running_span(pad, b)) {
            Some((start, _)) if start >= closed.load(Ordering::Acquire) => {
                gst::PadProbeReturn::Remove
            }
            _ => gst::PadProbeReturn::Drop,
        }
    });
    open_at
}

/// A leg's last buffer end, before and after its delay.
type Ends = (Arc<AtomicU64>, Arc<AtomicU64>);
type PendingSwap = Option<(gst::Pad, Ends, mpsc::SyncSender<Result<(u64, u64), String>>)>;

/// Relink the leg from `old` to `new` while no buffer is in flight on `old`, returning
/// where its previous audio ended.
fn idle_swap(old: &gst::Pad, new: &gst::Pad, ends: Ends) -> Result<(u64, u64), EngineError> {
    let (tx, rx) = mpsc::sync_channel(1);
    let pending: Arc<std::sync::Mutex<PendingSwap>> =
        Arc::new(std::sync::Mutex::new(Some((new.clone(), ends, tx))));
    let job = Arc::clone(&pending);
    let probe = old.add_probe(gst::PadProbeType::IDLE, move |old, _| {
        let taken = job.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some((new, (last_end, out_end), tx)) = taken {
            let outcome = relink(old, &new).map(|()| {
                (
                    last_end.load(Ordering::Acquire),
                    out_end.load(Ordering::Acquire),
                )
            });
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

/// Return once the leg's previous audio has passed every encoder input it feeds and the
/// pipeline clock, so a picture switched after the reply follows it. `out_end` is where
/// that audio ends in the mixer's time, whatever delay it was queued under.
fn drain(
    pipeline: &gst::Pipeline,
    index: usize,
    tracks: &[u8],
    out_end: u64,
) -> Result<(), EngineError> {
    let mut queued = 0u64;
    let mut taps = Vec::with_capacity(tracks.len());
    for &track in tracks {
        let mix_queue = element(pipeline, &format!("a_in_queue_{index}_{track}"))?;
        let level = element(pipeline, &track_name(PROGRAM_LEVEL_ELEMENT, track))?;
        let tail = graph::peer(&graph::sink_pad(&level)?)?.parent_element();
        queued = queued.max(max_queued_ns(&mix_queue) + tail.as_ref().map_or(0, max_queued_ns));
        let delay = element(pipeline, &track_name(AUDIO_DELAY_ELEMENT, track))?;
        taps.push((graph::peer(&source_pad(&delay)?)?, graph::sink_pad(&delay)?));
    }
    let global = || graph::offset_ns(pipeline, AUDIO_DELAY_ELEMENT);
    let now = pipeline
        .current_running_time()
        .map_or(0, gst::ClockTime::nseconds);
    let ahead = out_end.saturating_sub(now);
    let limit = Duration::from_nanos(
        ahead
            .saturating_add(u64::try_from(global()?).unwrap_or(0))
            .saturating_add(queued),
    );
    let deadline = Instant::now() + limit;
    if passed(&taps, out_end, deadline)
        && clock_passed(pipeline, out_end.saturating_add_signed(global()?), deadline)
    {
        return Ok(());
    }
    Err(EngineError::ParamsInvalid(format!(
        "audio-mix-drain-timeout: the previous audio did not leave the encoder input within \
         {limit:?}, so the leg keeps its binding"
    )))
}

fn max_queued_ns(queue: &gst::Element) -> u64 {
    if queue.find_property("max-size-time").is_some() {
        queue.property::<u64>("max-size-time")
    } else {
        0
    }
}

/// `taps` pair an encoder input with the pad ahead of the global delay, whose time is the
/// mixer's: a buffer's own place there decides, whatever the delay is set to meanwhile.
fn passed(taps: &[(gst::Pad, gst::Pad)], out_end: u64, deadline: Instant) -> bool {
    let (tx, rx) = mpsc::channel();
    let probes: Vec<_> = taps
        .iter()
        .map(|(pad, mixed)| {
            let (tx, reported, mixed) = (tx.clone(), AtomicBool::new(false), mixed.clone());
            let probe = pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                let past = info
                    .buffer()
                    .and_then(|buffer| graph::running_span(&mixed, buffer))
                    .is_some_and(|(_, end)| end >= out_end);
                if past && !reported.swap(true, Ordering::Relaxed) {
                    // A dropped receiver means the wait already ended.
                    let _ = tx.send(());
                }
                gst::PadProbeReturn::Ok
            });
            (pad, probe)
        })
        .collect();
    let reached = taps.iter().all(|_| {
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
