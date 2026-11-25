//! The engine↔meter bridge: the program-audio level handoff, the projection of a
//! host [`MeterObservation`] onto the wire `audio-level` [`Event`], and the
//! [`Engine`] methods that drive the lease across a stream's lifecycle.
//!
//! Split out of [`super::audio_meter`] and the engine facade so each holds one
//! concern: the coordinator owns the lease + device policy, this module owns how
//! the engine feeds it and how its observations reach the IPC bus.

use std::time::Instant;

use parking_lot::Mutex;

use cerastream_core::preview::{
    AudioMeterHost, MeterObservation, MeterOwner, MeterSidecar, UnavailableReason,
};
use cerastream_ipc::events::{
    Event, MeterOwner as WireOwner, MeterUnavailableReason as WireReason,
};
use cerastream_ipc::messages::StreamState;

use super::audio_meter::mode::MeterMode;
pub(crate) use super::audio_mix::levels::StreamingLevelTap;
use super::Engine;

pub(super) fn drain_events<S: MeterSidecar>(
    host: &mut AudioMeterHost<S>,
    streaming_identity: Option<&str>,
) -> Vec<Event> {
    let sidecar_identity = host.identity().map(str::to_owned);
    host.drain()
        .iter()
        .map(|obs| {
            let identity = match obs {
                MeterObservation::Level {
                    owner: MeterOwner::Streaming,
                    ..
                } => streaming_identity,
                _ => sidecar_identity.as_deref(),
            };
            observation_to_event(obs, identity)
        })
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
        let now = Instant::now();
        let registry = self.device_registry_guard();
        let mut meter = self.audio_meter.lock();
        let mut events = meter.tick(&registry, now);
        // AFTER the tick, so the tick's own reconcile has already resolved this
        // session's streaming identity for the sample about to be published.
        let reading = self.streaming_levels.take();
        // The card comes with the level it measured, never from a second look.
        let identity = reading
            .as_ref()
            .and_then(|reading| reading.card.as_deref())
            .and_then(|card| {
                registry
                    .list()
                    .into_iter()
                    .find(|device| device.id == card)
                    .and_then(cerastream_core::sources::stable_identity)
            });
        drop(registry);
        // Every wait is over. Held through the publish (meter, then engine), so a level
        // belongs to the session that still runs, or Stop came first and it is dropped.
        let inner = self.inner.lock();
        let session = inner.session.as_ref();
        let mixing = session.is_some_and(|session| session.audio_mix.is_some());
        if mixing {
            // A live mix owns its meters even when no idle capture sidecar exists.
            events.clear();
        }
        let running = session.filter(|_| inner.state != StreamState::Stopping);
        let reading = reading.filter(|reading| {
            running.is_some_and(|session| reading.measured_by(session.audio_mix.as_ref()))
        });
        match reading {
            Some(reading) if mixing => {
                let mut event = Event::audio_level(
                    WireOwner::Streaming,
                    identity,
                    &reading.level.rms_db,
                    &reading.level.peak_db,
                );
                if let Event::AudioLevel { inputs: target, .. } = &mut event {
                    *target = reading.inputs;
                }
                events.push(event);
            }
            Some(reading) => events.append(&mut meter.note_streaming_level(reading.level, now)),
            None => {}
        }
        for event in events {
            self.publish(event);
        }
    }

    /// Enter the launch's ADR-0007 §7 meter row: for a device row, reserve the card
    /// and release the idle audio sidecar; for the `none`/silence row, do neither.
    /// `Ok` after the device is positively released and off-limits to the meter (the
    /// program graph may now open it); `Err` is the typed
    /// `audio.device_busy`/`audio.start_failed` code the start fails with.
    pub(super) fn audio_meter_begin_stream(&self, mode: &MeterMode) -> Result<(), &'static str> {
        let events = self.audio_meter.lock().begin_stream(mode, Instant::now())?;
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
        drop(meter);
        for event in events {
            self.publish(event);
        }
    }

    /// Return the idle sidecar to the device after a stream stop: begin the release
    /// (before teardown) and confirm it (after teardown), reacquiring the sidecar.
    pub(super) fn audio_meter_stream_stopping(&self) {
        let events = self.audio_meter.lock().stream_stopping(Instant::now());
        for event in events {
            self.publish(event);
        }
    }

    pub(super) fn audio_meter_stream_released(&self) {
        release_stream_meter(&self.audio_meter, &self.bus);
    }
}

pub(super) fn release_stream_meter(
    meter: &Mutex<super::audio_meter::AudioMeter>,
    bus: &std::sync::OnceLock<cerastream_ipc::EventBus>,
) {
    let mut meter = meter.lock();
    meter.set_streaming_device(None);
    let events = meter.stream_released(Instant::now());
    drop(meter);
    for event in events {
        if let Some(bus) = bus.get() {
            bus.publish(event);
        }
    }
}
