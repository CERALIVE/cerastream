//! The engine↔meter bridge: the program-audio level handoff, the projection of a
//! host [`MeterObservation`] onto the wire `audio-level` [`Event`], and the
//! [`Engine`] methods that drive the lease across a stream's lifecycle.
//!
//! Split out of [`super::audio_meter`] and the engine facade so each holds one
//! concern: the coordinator owns the lease + device policy, this module owns how
//! the engine feeds it and how its observations reach the IPC bus.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::Poll;
use std::time::Instant;

use parking_lot::Mutex;

use cerastream_core::config::AudioBackend;
use cerastream_core::preview::{
    AudioMeterHost, MeterObservation, MeterOwner, MeterSidecar, UnavailableReason,
};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::{
    Event, MeterOwner as WireOwner, MeterUnavailableReason as WireReason,
};
use cerastream_ipc::messages::{
    EventTopic, SetMeterTargetsParams, SetMeterTargetsResult, StreamState,
};
use cerastream_ipc::EventBus;

use super::audio_meter::{mode::MeterMode, AudioMeter, MeterCandidates};
use super::audio_mix::levels::MeterReadings;
pub(crate) use super::audio_mix::levels::StreamingLevelTap;
use super::{Engine, Inner};

/// Meter state the IPC paths reach without the meter lock.
#[derive(Default)]
pub(super) struct MeterGate {
    /// A subscriber found the meter busy, or a meter path drained host observations
    /// and published none of them (a fenced tick, a refused start): the next open tick
    /// publishes the current snapshot, and no hydration is served until then. Every
    /// meter path publishes what it drains, sets this, or replaces what it drained.
    owed: AtomicBool,
    /// The one meter job that may hold a blocking-pool thread while it waits for the meter.
    jobs: Arc<tokio::sync::Mutex<()>>,
}

/// `None` while a Stop fences meter delivery; otherwise whether `readings` belong to
/// the current session.
fn meter_fence(inner: &Inner, readings: &MeterReadings) -> Option<bool> {
    let fenced = inner.state == StreamState::Stopping
        || inner.operator_stop_matched()
        || (inner.session.is_none()
            && inner
                .retiring
                .as_ref()
                .is_some_and(|slot| !slot.has_idle_reload()));
    (!fenced).then(|| {
        inner
            .session
            .as_ref()
            .is_some_and(|session| readings.measured_by(session))
    })
}

/// The drain of the single-preference host, whose snapshot hydrates. Publish what it
/// returns, or set `MeterGate::owed`: the host has already committed it as hydratable
/// state. Target captures drain privately; only `publish_targets`' output hydrates.
pub(super) fn drain_events<S: MeterSidecar>(host: &mut AudioMeterHost<S>) -> Vec<Event> {
    let sidecar_identity = host.identity().map(str::to_owned);
    host.drain()
        .iter()
        .map(|obs| observation_to_event(obs, sidecar_identity.as_deref()))
        .collect()
}

/// Map a host [`MeterObservation`] onto the wire `audio-level` [`Event`].
pub(super) fn observation_to_event(obs: &MeterObservation, identity: Option<&str>) -> Event {
    match obs {
        MeterObservation::Level {
            owner,
            rms_db,
            peak_db,
        } => Event::audio_level(
            wire_owner(*owner),
            identity.map(str::to_owned),
            rms_db,
            peak_db,
        ),
        MeterObservation::Unavailable { reason } => {
            Event::audio_level_unavailable(wire_reason(*reason))
        }
    }
}

pub(super) fn wire_owner(owner: MeterOwner) -> WireOwner {
    match owner {
        MeterOwner::Sidecar => WireOwner::Sidecar,
        MeterOwner::Streaming => WireOwner::Streaming,
    }
}

pub(super) fn wire_reason(reason: UnavailableReason) -> WireReason {
    match reason {
        UnavailableReason::DeviceBusy => WireReason::DeviceBusy,
        UnavailableReason::NoDevice => WireReason::NoDevice,
        UnavailableReason::ModeNone => WireReason::ModeNone,
        UnavailableReason::Handoff => WireReason::Handoff,
    }
}

impl Engine {
    /// Advance the always-on audio meter one run-loop tick: reconcile the selected
    /// ALSA device against the hotplug registry, poll a throttled level, and publish
    /// the resulting `audio-level` events. Driven from `run.rs` alongside the other
    /// periodic ticks.
    pub fn audio_meter_tick(&self) {
        let readings = self.streaming_levels.take();
        self.advance_audio_meter(readings, Instant::now());
    }

    pub(super) fn advance_audio_meter(&self, mut readings: MeterReadings, now: Instant) {
        // Read the registry and let it go: `list-devices` and hotplug never wait for
        // the device work below.
        let (registry, mix_identity) = {
            let registry = self.device_registry_guard();
            let mix_identity = readings
                .card
                .as_deref()
                .and_then(|card| registry.get(card))
                .and_then(cerastream_core::sources::stable_identity);
            (MeterCandidates::read(&registry), mix_identity)
        };
        let mut meter = self.audio_meter.lock();
        // The tap and graph locks are already released.
        let mut inner = self.inner.lock();
        let Some(current) = meter_fence(&inner, &readings) else {
            return;
        };
        // A fresh tail on the deadline is not a stall, even before all inputs report.
        if current && readings.program_delivered {
            meter.note_program_delivery(now);
        }
        // Sidecar opens and releases run without `inner`: a Stop, a reload or
        // `list-devices` never waits for them.
        let events =
            parking_lot::MutexGuard::unlocked(&mut inner, || meter.tick_with(&registry, now));
        // Keep the Stop fence through publication so Stop cannot overtake a current
        // delivery. A tick it fenced publishes nothing. The program's report is written
        // only below, so it stays as sent; what the device work coalesced is owed, and
        // hydration serves none of it until the repayment has sent it to everyone.
        let Some(current) = meter_fence(&inner, &readings) else {
            self.meter_gate.owed.store(true, Ordering::Release);
            return;
        };
        let mut events = meter.tick_report(events, now);
        if let Some(frame) = readings.frame.take().filter(|_| current) {
            events.extend(meter.publish_program_level(frame, mix_identity, now));
        }
        if self.meter_gate.owed.swap(false, Ordering::AcqRel) {
            events.extend(meter.hydration());
        }
        meter.note_published(&events);
        // The meter lock also fences replaced idle rosters. The bus send does not block.
        for event in events {
            self.publish(event);
        }
    }

    /// Enter the launch's ADR-0007 §7 meter row: for a row with audio, bar
    /// and release the captures that cannot share a card with a program that opens it
    /// through `backend`; for the `none`/silence row, do neither. `Ok` after each is
    /// positively released and off-limits to the meter (the program graph may now open
    /// them); `Err` is the typed `audio.device_busy`/`audio.start_failed` code the start
    /// fails with.
    pub(super) fn audio_meter_begin_stream(
        &self,
        mode: &MeterMode,
        backend: AudioBackend,
    ) -> Result<(), &'static str> {
        let mut meter = self.audio_meter.lock();
        // The previous bus worker is joined before another launch is admitted.
        // Clear its last queued sample before the new program can own the meter.
        self.streaming_levels.configure(None);
        let events = meter
            .begin_stream(mode, backend, Instant::now())
            .inspect_err(|_| self.meter_gate.owed.store(true, Ordering::Release))?;
        meter.note_published(&events);
        for event in events {
            self.publish(event);
        }
        Ok(())
    }

    /// Name the ALSA device the program pipeline opened, so levels metered off its
    /// audio tail are attributed to that card rather than to the idle sidecar's.
    pub(super) fn audio_meter_set_streaming_device(&self, device: Option<String>) {
        self.audio_meter.lock().set_streaming_device(device);
    }

    /// Confirm the program pipeline reached PLAYING (`started`) or failed to start.
    pub(super) fn audio_meter_confirm_stream(&self, started: bool) {
        let mut meter = self.audio_meter.lock();
        if !started {
            meter.set_streaming_device(None);
        }
        let events = meter.confirm_stream(started, Instant::now());
        meter.note_published(&events);
        for event in events {
            self.publish(event);
        }
    }

    /// Return the idle sidecar to the device around a stream stop: begin the return
    /// before teardown, and reacquire once teardown has run (`audio_meter_stream_released`,
    /// which an ordinary stop calls whether or not the pipeline reached NULL).
    pub(super) fn audio_meter_stream_stopping(&self) {
        let mut meter = self.audio_meter.lock();
        let events = meter.stream_stopping(Instant::now());
        meter.note_published(&events);
        for event in events {
            self.publish(event);
        }
    }

    pub(super) fn audio_meter_stream_released(&self) {
        release_stream_meter(&self.audio_meter, &self.bus);
    }

    /// The hydration for a late `audio-level` subscriber, read without waiting. The
    /// meter lock is held across device work, and by the tick while it waits for
    /// `inner`, so a subscribe that waited would park its IPC worker. A busy meter
    /// sends no hydration now and owes the snapshot to the next meter tick. So does a
    /// meter that already owes one: its state then reaches every subscriber at once.
    pub(super) fn meter_hydration(&self) -> Option<Event> {
        let Some(meter) = self.audio_meter.try_lock() else {
            self.meter_gate.owed.store(true, Ordering::Release);
            return None;
        };
        // Only a tick holding the meter pays the debt, so while this guard lives a debt
        // read here is still owed and needs no second store.
        if self.meter_gate.owed.load(Ordering::Acquire) {
            return None;
        }
        meter.hydration()
    }

    /// Replace the idle per-input meter targets (`set-meter-targets`). Nothing opens
    /// here: the next meter tick reconciles them. The reply follows the change and
    /// its fence.
    pub(super) async fn apply_meter_targets(
        &self,
        params: SetMeterTargetsParams,
    ) -> Result<SetMeterTargetsResult, EngineError> {
        let bus = Arc::clone(&self.bus);
        self.on_meter(move |meter| replace_targets(meter, &bus, params))
            .await
    }

    /// Name the card the idle meter tries first (`reload-config`'s
    /// `audio.meter_device`; `None` is Auto).
    pub(super) async fn set_meter_preference(
        &self,
        device: Option<String>,
    ) -> Result<(), EngineError> {
        self.on_meter(move |meter| meter.set_preferred_device(device))
            .await
    }

    /// Run `apply` under the meter lock, waited for on the blocking pool: an IPC
    /// request that waited inline would park its worker, for the reason above. Jobs run
    /// one at a time, in order of entry into the meter queue. A job enters it on this
    /// call's first poll, unconstrained so the task's cooperative budget cannot defer
    /// that, and a task owns its place from then on, so a request dropped while it
    /// waits still writes; the turn travels with the job.
    async fn on_meter<T: Send + 'static>(
        &self,
        apply: impl FnOnce(&mut AudioMeter) -> T + Send + 'static,
    ) -> Result<T, EngineError> {
        let mut turn = Box::pin(Arc::clone(&self.meter_gate.jobs).lock_owned());
        let entered = tokio::task::coop::unconstrained(std::future::poll_fn(|cx| {
            Poll::Ready(turn.as_mut().poll(cx))
        }))
        .await;
        let meter = Arc::clone(&self.audio_meter);
        let job = tokio::spawn(async move {
            let turn = match entered {
                Poll::Ready(turn) => turn,
                Poll::Pending => turn.await,
            };
            tokio::task::spawn_blocking(move || {
                let _turn = turn;
                let value = apply(&mut meter.lock());
                #[cfg(test)]
                seam::applied(&meter);
                value
            })
            .await
        });
        #[cfg(test)]
        seam::entering(&self.audio_meter);
        match job.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) | Err(error) => {
                Err(EngineError::Internal(format!("meter worker: {error}")))
            }
        }
    }
}

fn replace_targets(
    meter: &mut AudioMeter,
    bus: &OnceLock<EventBus>,
    params: SetMeterTargetsParams,
) -> SetMeterTargetsResult {
    if meter.set_targets(&params.targets) {
        // Levels are published under the meter lock, so every one published before
        // this change is numbered below the fence.
        if let Some(bus) = bus.get() {
            bus.fence(EventTopic::AudioLevel);
        }
    }
    SetMeterTargetsResult {
        targets: params.targets,
    }
}

pub(super) fn release_stream_meter(
    meter: &Mutex<super::audio_meter::AudioMeter>,
    bus: &OnceLock<EventBus>,
) {
    let mut meter = meter.lock();
    meter.set_streaming_device(None);
    let events = meter.stream_released(Instant::now());
    meter.note_published(&events);
    for event in events {
        if let Some(bus) = bus.get() {
            bus.publish(event);
        }
    }
}

/// Tells a test that an IPC request's meter job is submitted, its place in the meter
/// queue taken (`on_meter`), and that its write is done. It only signals: it never parks the
/// caller or hands its worker away.
#[cfg(test)]
pub(super) mod seam {
    use std::sync::{Arc, Mutex, PoisonError, Weak};

    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

    type Meter = parking_lot::Mutex<crate::engine::audio_meter::AudioMeter>;
    type Signals = (UnboundedSender<()>, UnboundedSender<()>);

    static ARMED: Mutex<Vec<(Weak<Meter>, Signals)>> = Mutex::new(Vec::new());

    /// The receivers of `meter`'s entering and applied signals.
    pub(in crate::engine) fn arm(
        meter: &Arc<Meter>,
    ) -> (UnboundedReceiver<()>, UnboundedReceiver<()>) {
        let (entered, entering) = unbounded_channel();
        let (done, applied) = unbounded_channel();
        ARMED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((Arc::downgrade(meter), (entered, done)));
        (entering, applied)
    }

    pub(super) fn entering(meter: &Meter) {
        signal(meter, |signals| &signals.0);
    }

    pub(super) fn applied(meter: &Meter) {
        signal(meter, |signals| &signals.1);
    }

    fn signal(meter: &Meter, which: fn(&Signals) -> &UnboundedSender<()>) {
        let armed = ARMED.lock().unwrap_or_else(PoisonError::into_inner);
        for (armed, signals) in armed.iter() {
            if std::ptr::eq(armed.as_ptr(), meter) {
                let _ = which(signals).send(());
            }
        }
    }
}
