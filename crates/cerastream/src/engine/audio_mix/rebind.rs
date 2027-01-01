//! `switch-audio` with `input_id`: re-bind one running mix leg to another capture,
//! keeping the leg's id, gain, mute, delay and tracks.
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

use cerastream_core::sources::{DeviceKind, DeviceRegistry};
use cerastream_ipc::constants::AUDIO_SILENCE_INPUT_ID;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::{
    AudioInputConfig, InputMode, MediaClass, StartParams, SwitchAudioParams, SwitchAudioResult,
};
use cerastream_ipc::EventBus;
use gst::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;

use super::super::audio::audio_device_unavailable;
use super::super::capture_resilience::StartOrigin;
use super::super::{Engine, Inner, AUDIO_DELAY_ELEMENT, PROGRAM_LEVEL_ELEMENT};
use super::graph::{self, Capture, CaptureOpen};
use super::{capture_key, element, invalid, source_pad, track_name, ProgramAudioMix};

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
        if open
            || target == AUDIO_SILENCE_INPUT_ID
            || mix.bound.as_ref().map_or_else(
                || self.lists_audio_device(target),
                |bound| bound.contains(target),
            )
        {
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

/// Admit a pad operation under the same handoff Stop uses to classify EOS sources.
fn route<'a>(
    mix: &'a ProgramAudioMix,
    inner: &Mutex<Inner>,
) -> Result<parking_lot::MutexGuard<'a, ()>, EngineError> {
    let routing = mix.routing.lock();
    if mix.fence.retired() || !owns_graph(&inner.lock(), mix) {
        return Err(invalid("audio-mix-inactive"));
    }
    Ok(routing)
}

/// One re-bind's place in request order.
type Turn = tokio::sync::OwnedMutexGuard<()>;

/// A finished re-bind's answer, and the one place it commits. Dropped unread, because the
/// client went away, it still commits and tells everyone else.
struct Answer {
    mix: ProgramAudioMix,
    inner: Arc<Mutex<Inner>>,
    bus: Arc<OnceLock<EventBus>>,
    leg: String,
    key: String,
    mode: InputMode,
    outcome: Option<Result<(), EngineError>>,
    /// Held until it committed, so the next re-bind's binding is the later one saved.
    _turn: Option<Turn>,
}

impl Answer {
    fn give(mut self) -> Result<(), EngineError> {
        self.assemble()
    }

    /// Every wait is over. Held through the event, so the saved binding, the event and the
    /// reply belong to the session that still owns the mix, or Stop came first and there is
    /// none of them.
    fn assemble(&mut self) -> Result<(), EngineError> {
        let Some(outcome) = self.outcome.take() else {
            return Ok(());
        };
        let mut inner = self.inner.lock();
        if !owns_graph(&inner, &self.mix) {
            return Err(invalid("audio-mix-inactive"));
        }
        outcome?;
        save(&mut inner, &self.leg, &self.key);
        #[cfg(test)]
        self.mix.reach("announcing");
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

/// Keep `leg` bound to `key` for rebuilds and reconnects.
fn save(inner: &mut Inner, leg: &str, key: &str) {
    inner.remember_live_params(crate::engine::intent::LiveField::Audio, |saved| {
        let inputs = saved.audio.as_mut().and_then(|audio| audio.inputs.as_mut());
        let input = inputs.and_then(|inputs| inputs.iter_mut().find(|i| i.input_id == leg));
        if let Some(input) = input {
            bind(input, key);
        }
    });
}

/// Bind every leg of `to` as `from` binds it, so a picture put back keeps its own sound.
pub(in crate::engine) fn copy_bindings(from: &StartParams, to: &mut StartParams) {
    let inputs = |params: &StartParams| params.audio.as_ref()?.inputs.clone();
    let Some(bound) = inputs(from) else { return };
    let legs = to.audio.as_mut().and_then(|audio| audio.inputs.as_mut());
    for leg in legs.into_iter().flatten() {
        if let Some(kept) = bound.iter().find(|kept| kept.input_id == leg.input_id) {
            bind(leg, capture_key(kept));
        }
    }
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
    fn run(self, turn: Turn) -> Answer {
        let job = {
            let inner = self.inner.lock();
            if owns_graph(&inner, &self.mix) && !inner.operator_stop_matched() {
                self.mix.safety.kept.as_ref().map(|kept| kept.hold_job())
            } else {
                None
            }
        };
        let (outcome, unread) = self.apply();
        let pipeline = self.pipeline.clone();
        let safety = self.mix.safety.clone();
        let close = move || {
            let _job = job;
            for capture in unread {
                graph::release(&pipeline, capture, &safety);
            }
        };
        let turn = if outcome.is_err() && owns_graph(&self.inner.lock(), &self.mix) {
            // A capture refused behind a stalled encoder closes when its thread returns;
            // the refusal does not wait for it, the turn does.
            tokio::task::spawn_blocking(move || {
                close();
                drop(turn);
            });
            None
        } else {
            close();
            Some(turn)
        };
        #[cfg(test)]
        self.mix.reach("finished");
        Answer {
            mix: self.mix,
            inner: self.inner,
            bus: self.bus,
            leg: self.leg,
            key: self.key,
            mode: self.mode,
            outcome: Some(outcome),
            _turn: turn,
        }
    }

    /// The outcome, and the captures no leg reads any more.
    fn apply(&self) -> (Result<(), EngineError>, Vec<Capture>) {
        if self.mix.fence.retired() || !owns_graph(&self.inner.lock(), &self.mix) {
            return (Err(invalid("audio-mix-inactive")), Vec::new());
        }
        #[cfg(test)]
        self.mix.reach("admitted");
        let opened = match self.open_target() {
            Ok(opened) => opened,
            Err(error) => return (Err(error), Vec::new()),
        };
        #[cfg(test)]
        self.mix.reach("opened");
        let result = self
            .mix
            .swap(&self.inner, &self.pipeline, self.index, &self.key)
            .and_then(|swapped| {
                #[cfg(test)]
                self.mix.reach("swapped");
                self.settle(swapped)
            });
        let unread = {
            let _routing = self.mix.routing.lock();
            let current = owns_graph(&self.inner.lock(), &self.mix);
            if current {
                self.mix.take_unread(|_| true)
            } else {
                // A late open may miss Stop's cleanup, but an attached capture
                // belongs to that Stop until the connected program drains.
                self.mix.take_unread(|key| opened && key == self.key)
            }
        };
        #[cfg(test)]
        self.mix.reach("closing");
        (result, unread)
    }

    /// Wait for the previous audio to leave the encoder inputs, else put the leg back.
    fn settle(&self, swapped: Swapped) -> Result<(), EngineError> {
        if swapped.from == AUDIO_SILENCE_INPUT_ID {
            return Ok(());
        }
        #[cfg(test)]
        self.mix.reach("draining");
        let drained = self.drain(&swapped);
        #[cfg(test)]
        self.mix.reach("drained");
        if drained.is_ok() {
            return drained;
        }
        self.mix
            .restore(&self.inner, &self.pipeline, self.index, swapped)?;
        drained
    }

    /// Whether this job opened the target, rather than joining a capture already open.
    fn open_target(&self) -> Result<bool, EngineError> {
        if self.mix.graph.lock().captures.contains_key(&self.key) {
            return Ok(false);
        }
        // Stop waits for this open, so it ends with a capture Stop can close or none.
        let Some(_opening) = self.mix.fence.open() else {
            return Err(invalid("audio-mix-inactive"));
        };
        let capture = self
            .mix
            .open_live(&self.pipeline, &self.key, &self.registry)?;
        self.mix.graph.lock().insert(self.key.clone(), capture);
        Ok(true)
    }

    /// Return once the leg's previous audio has passed every encoder input it feeds and the
    /// pipeline clock, so a picture switched after the reply follows it, or the mix is
    /// retired. `out_end` is where that audio ends in the mixer's time, whatever delay it was
    /// queued under.
    fn drain(&self, swapped: &Swapped) -> Result<(), EngineError> {
        let (pipeline, out_end) = (&self.pipeline, swapped.out_end);
        let mut queued = 0u64;
        let mut queues = Vec::new();
        let mut taps = Vec::with_capacity(swapped.tracks.len());
        for &track in &swapped.tracks {
            let mix_queue = element(pipeline, &format!("a_in_queue_{}_{track}", self.index))?;
            let level = element(pipeline, &track_name(PROGRAM_LEVEL_ELEMENT, track))?;
            let tail = graph::peer(&graph::sink_pad(&level)?)?.parent_element();
            let cap = |queue: &gst::Element| queue_ns(queue, "max-size-time");
            queued = queued.max(cap(&mix_queue) + tail.as_ref().map_or(0, cap));
            queues.extend([Some(mix_queue), tail].into_iter().flatten());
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
        let reached = self.passed(&taps, out_end, deadline);
        if reached && self.clock_passed(out_end.saturating_add_signed(global()?), deadline) {
            return Ok(());
        }
        if self.mix.fence.retired() {
            return Err(invalid("audio-mix-inactive"));
        }
        // Where the audio sat tells a stalled encoder (tail full) from a stalled mixer (leg
        // queue full) or audio that passed the encoder inputs unmatched (neither). `ended`
        // tells the last apart from a stream whose end already passed an encoder input.
        let ended = taps
            .iter()
            .any(|(input, _)| input.pad_flags().contains(gst::PadFlags::EOS));
        let held: Vec<_> = queues
            .iter()
            .map(|queue| {
                let ms = queue_ns(queue, "current-level-time") / 1_000_000;
                format!("{}={ms}ms", queue.name())
            })
            .collect();
        let (leg, held) = (&self.leg, held.join(" "));
        let running = pipeline.current_running_time().map_or_else(
            || "unknown".to_string(),
            |time| format!("{}ns", time.nseconds()),
        );
        cerastream_core::jlog!(
            Warning,
            "audio-mix re-bind of {leg} refused after {limit:?}: encoder inputs reached={reached} \
             ended={ended}, old audio ends at {out_end}ns, running time {running}, queued {held}"
        );
        Err(drain_timeout(limit))
    }

    /// `taps` pair an encoder input with the pad ahead of the global delay, whose time is the
    /// mixer's: a buffer's own place there decides, whatever the delay is set to meanwhile.
    fn passed(&self, taps: &[(gst::Pad, gst::Pad)], out_end: u64, deadline: Instant) -> bool {
        let waiting = Arc::new(AtomicUsize::new(taps.len()));
        let probes: Vec<_> = taps
            .iter()
            .map(|(pad, mixed)| {
                let (fence, waiting) = (Arc::clone(&self.mix.fence), Arc::clone(&waiting));
                let (reported, mixed) = (AtomicBool::new(false), mixed.clone());
                let probe = pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    let past = info
                        .buffer()
                        .and_then(|buffer| graph::running_span(&mixed, buffer))
                        .is_some_and(|(_, end)| end >= out_end);
                    if past && !reported.swap(true, Ordering::Relaxed) {
                        waiting.fetch_sub(1, Ordering::AcqRel);
                        fence.wake();
                    }
                    gst::PadProbeReturn::Ok
                });
                (pad, probe)
            })
            .collect();
        let reached = self
            .mix
            .fence
            .wait_until(deadline, || waiting.load(Ordering::Acquire) == 0);
        for (pad, probe) in probes {
            if let Some(probe) = probe {
                pad.remove_probe(probe);
            }
        }
        reached
    }

    fn clock_passed(&self, target: u64, deadline: Instant) -> bool {
        let (Some(clock), Some(base)) = (self.pipeline.clock(), self.pipeline.base_time()) else {
            return false;
        };
        let at = base + gst::ClockTime::from_nseconds(target);
        loop {
            let ahead = at.saturating_sub(clock.time());
            if ahead.is_zero() {
                return true;
            }
            let until = Instant::now() + Duration::from_nanos(ahead.nseconds());
            // A native clock read must not hold the lock Stop takes to retire the fence.
            if until > deadline
                || (!self.mix.fence.wait_until(until, || false) && self.mix.fence.retired())
            {
                return false;
            }
        }
    }
}

fn drain_timeout(limit: Duration) -> EngineError {
    EngineError::ParamsInvalid(format!(
        "audio-mix-drain-timeout: the previous audio did not leave the encoder input within \
         {limit:?}, so the leg keeps its binding"
    ))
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
    fn take_unread(&self, dispose: impl Fn(&str) -> bool) -> Vec<Capture> {
        let mut graph = self.graph.lock();
        let keys: Vec<String> = graph
            .captures
            .keys()
            .filter(|capture| dispose(capture) && !graph.reads_capture(capture))
            .cloned()
            .collect();
        keys.iter()
            .filter_map(|capture| graph.captures.remove(capture))
            .inspect(|capture| capture.program_eos(false))
            .collect()
    }

    /// Put leg `index` back on the capture it left, at once: behind a stalled encoder no
    /// idle point may ever come.
    fn restore(
        &self,
        inner: &Mutex<Inner>,
        pipeline: &gst::Pipeline,
        index: usize,
        swapped: Swapped,
    ) -> Result<(), EngineError> {
        let Ok(routing) = route(self, inner) else {
            return Ok(());
        };
        *swapped.pending.lock() = false;
        let (current, tee, changes) = {
            let graph = self.graph.lock();
            let before = graph::suppressed(&graph.legs, None);
            let after = graph::suppressed(&graph.legs, Some((index, &swapped.from)));
            let (leg, capture) = graph
                .legs
                .get(index)
                .zip(graph.captures.get(&swapped.from))
                .ok_or_else(missing)?;
            (
                leg.upstream.clone(),
                capture.tee.clone(),
                graph::mute_changes(pipeline, &before, &after)?,
            )
        };
        let pad = graph::request_branch(&tee)?;
        // Muted before it joins, unmuted only once it left: never two feeds on one track.
        for change in changes.iter().filter(|change| change.mute) {
            change.set()?;
        }
        if let Err(error) = relink(&current, &pad) {
            drop(routing);
            release_branch(&pad);
            return Err(EngineError::Internal(format!("audio leg restore: {error}")));
        }
        {
            let mut graph = self.graph.lock();
            let leg = &mut graph.legs[index];
            leg.upstream = pad;
            leg.bound = swapped.from;
            // A buffer of the refused capture can still be arriving.
            leg.since = u64::MAX;
        }
        let unmute = changes
            .iter()
            .filter(|change| !change.mute)
            .try_for_each(|change| change.set());
        // A removed pad can still be returning from a push. Stop need not wait
        // for it to release the routing handoff or classify the connected reader.
        drop(routing);
        release_branch(&current);
        self.refresh_capture_latency(pipeline);
        unmute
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
        let open = CaptureOpen {
            pipeline,
            backend: self.backend,
            origin: StartOrigin::Operator,
            factory: &self.factory,
            bound: self.bound.as_deref(),
            safety: &self.safety,
        };
        open.capture(key, serial, registry, false)
            .and_then(|capture| {
                #[cfg(test)]
                self.reach("starting-capture");
                graph::start(pipeline, capture, &self.safety)
            })
            .map_err(|error| match error {
                EngineError::Internal(_) if key != AUDIO_SILENCE_INPUT_ID => {
                    audio_device_unavailable(self.backend, key)
                }
                error => error,
            })
    }

    /// Move leg `index` onto capture `key`, gated until the mutes it changes are armed.
    fn swap(
        &self,
        inner: &Arc<Mutex<Inner>>,
        pipeline: &gst::Pipeline,
        index: usize,
        key: &str,
    ) -> Result<Swapped, EngineError> {
        let (old, new, changes) = {
            let _routing = route(self, inner)?;
            let graph = self.graph.lock();
            let (leg, capture) = graph
                .legs
                .get(index)
                .zip(graph.captures.get(key))
                .ok_or_else(missing)?;
            let before = graph::suppressed(&graph.legs, None);
            let after = graph::suppressed(&graph.legs, Some((index, key)));
            let (old, tee) = (leg.upstream.clone(), capture.tee.clone());
            drop(graph);
            let changes = graph::mute_changes(pipeline, &before, &after)?;
            (old, graph::request_branch(&tee)?, changes)
        };
        let open_at = gate(&new);
        let mix = self.clone();
        let inner = Arc::clone(inner);
        let key = key.to_owned();
        let pad = new.clone();
        let swapped = idle_swap(&old, move |old| {
            #[cfg(test)]
            mix.reach("idle-splice");
            let _routing = route(&mix, &inner)?;
            relink(old, &pad)
                .map_err(|e| EngineError::Internal(format!("audio leg re-bind: {e}")))?;
            let (boundary, out_end, from, tracks) = {
                let mut graph = mix.graph.lock();
                graph
                    .captures
                    .get(&key)
                    .ok_or_else(missing)?
                    .program_eos(true);
                let leg = graph.legs.get_mut(index).ok_or_else(missing)?;
                let boundary = leg.last_end.load(Ordering::Acquire);
                let out_end = leg.settled();
                leg.upstream = pad;
                leg.since = out_end;
                let from = std::mem::replace(&mut leg.bound, key);
                (boundary, out_end, from, leg.tracks.clone())
            };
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
        })
        .inspect_err(|_| release_branch(&new))?;
        release_branch(&old);
        self.refresh_capture_latency(pipeline);
        Ok(swapped)
    }

    // A PipeWire bridge sets its latency before it has a bus. NO_RECONFIGURE
    // leaves the old wait in place. Query the connected graph outside the
    // idle probe and routing lock, including when a refused swap is undone.
    fn refresh_capture_latency(&self, pipeline: &gst::Pipeline) {
        if self.backend == cerastream_core::config::AudioBackend::Pipewire {
            if let Err(error) = pipeline.recalculate_latency() {
                cerastream_core::jlog!(Warning, "audio mix latency after re-bind: {error}");
            }
        }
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

/// Relink the leg from `old` to `new` while no buffer is in flight on `old`.
fn idle_swap<T: Send + 'static>(
    old: &gst::Pad,
    splice: impl FnOnce(&gst::Pad) -> Result<T, EngineError> + Send + 'static,
) -> Result<T, EngineError> {
    let (tx, rx) = mpsc::sync_channel(1);
    let pending = Arc::new(Mutex::new(Some((splice, tx))));
    let job = Arc::clone(&pending);
    let probe = old.add_probe(gst::PadProbeType::IDLE, move |old, _| {
        let taken = job.lock().take();
        if let Some((splice, tx)) = taken {
            let _ = tx.send(splice(old));
        }
        gst::PadProbeReturn::Remove
    });
    match rx.recv_timeout(SWAP_IDLE_TIMEOUT) {
        Ok(outcome) => outcome,
        // Taken back before the probe ran, so it never will.
        Err(_) if pending.lock().take().is_some() => {
            if let Some(probe) = probe {
                old.remove_probe(probe);
            }
            // Its audio is stuck ahead of the encoder: no drain could end either.
            Err(drain_timeout(SWAP_IDLE_TIMEOUT))
        }
        Err(_) => rx.recv().unwrap_or_else(|_| {
            Err(EngineError::Internal(
                "audio leg re-bind: the swap was abandoned".into(),
            ))
        }),
    }
}

fn relink(old: &gst::Pad, new: &gst::Pad) -> Result<(), String> {
    let sink = old
        .peer()
        .ok_or_else(|| "the leg has no capture".to_string())?;
    old.unlink(&sink).map_err(|error| error.to_string())?;
    // Both captures already offer the same normalized PCM. Do not send a
    // synchronous upstream reconfigure while serializing the handoff.
    let checks = gst::PadLinkCheck::DEFAULT | gst::PadLinkCheck::NO_RECONFIGURE;
    if let Err(error) = new.link_full(&sink, checks) {
        if let Err(restore) = old.link_full(&sink, checks) {
            cerastream_core::jlog!(Error, "audio leg lost its capture: {restore:?}");
        }
        return Err(format!("{error:?}"));
    }
    Ok(())
}

fn queue_ns(queue: &gst::Element, property: &str) -> u64 {
    if queue.find_property(property).is_some() {
        queue.property::<u64>(property)
    } else {
        0
    }
}
