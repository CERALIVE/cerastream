//! The engine↔meter bridge: the program-audio level handoff, the projection of a
//! host [`MeterObservation`] onto the wire `audio-level` [`Event`], and the
//! [`Engine`] methods that drive the lease across a stream's lifecycle.
//!
//! Split out of [`super::audio_meter`] and the engine facade so each holds one
//! concern: the coordinator owns the lease + device policy, this module owns how
//! the engine feeds it and how its observations reach the IPC bus.

use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;

use cerastream_core::preview::{
    AudioLevel, AudioMeterHost, MeterObservation, MeterOwner, MeterSidecar, UnavailableReason,
};
use cerastream_ipc::events::{
    Event, MeterOwner as WireOwner, MeterUnavailableReason as WireReason,
};

use super::audio_meter::mode::MeterMode;
use super::Engine;

/// The latest program-audio `level` sample, handed from the session's GStreamer bus
/// thread to the engine tick that drives the meter.
///
/// Latest-wins rather than a queue: a meter is a live reading, so a backlog of stale
/// samples is worthless and an unbounded one is a leak. The bus thread never blocks
/// on the reader.
#[derive(Clone, Default)]
pub(crate) struct StreamingLevelTap(Arc<Mutex<Option<AudioLevel>>>);

impl StreamingLevelTap {
    pub(crate) fn note(&self, level: AudioLevel) {
        *self.0.lock() = Some(level);
    }

    pub(crate) fn take(&self) -> Option<AudioLevel> {
        self.0.lock().take()
    }
}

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
        if let Some(level) = self.streaming_levels.take() {
            events.extend(meter.note_streaming_level(level, now));
        }
        drop(meter);
        drop(registry);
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
