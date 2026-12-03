//! The engine↔meter bridge: the program-audio level handoff, the projection of a
//! host [`MeterObservation`] onto the wire `audio-level` [`Event`], and the
//! [`Engine`] methods that drive the lease across a stream's lifecycle.
//!
//! Split out of [`super::audio_meter`] and the engine facade so each holds one
//! concern: the coordinator owns the lease + device policy, this module owns how
//! the engine feeds it and how its observations reach the IPC bus.

use std::time::Instant;

use parking_lot::Mutex;

use cerastream_core::config::AudioBackend;
use cerastream_core::preview::{
    AudioMeterHost, MeterObservation, MeterOwner, MeterSidecar, UnavailableReason,
};
use cerastream_ipc::events::{
    Event, MeterOwner as WireOwner, MeterUnavailableReason as WireReason,
};
use cerastream_ipc::messages::{
    EventTopic, SetMeterTargetsParams, SetMeterTargetsResult, StreamState,
};

use super::audio_meter::mode::MeterMode;
pub(crate) use super::audio_mix::levels::StreamingLevelTap;
use super::Engine;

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

    pub(super) fn advance_audio_meter(
        &self,
        readings: super::audio_mix::levels::MeterReadings,
        now: Instant,
    ) {
        let registry = self.device_registry_guard();
        let mut meter = self.audio_meter.lock();
        // The tap and graph locks are already released. Keep the session fence through
        // publication so Stop cannot overtake a current delivery.
        let inner = self.inner.lock();
        if inner.state == StreamState::Stopping
            || inner.operator_stop_matched()
            || (inner.session.is_none()
                && inner
                    .retiring
                    .as_ref()
                    .is_some_and(|slot| !slot.has_idle_reload()))
        {
            return;
        }
        let current = inner.state != StreamState::Stopping
            && inner
                .session
                .as_ref()
                .is_some_and(|session| readings.measured_by(session));
        // A fresh tail on the deadline is not a stall, even before all inputs report.
        if current && readings.program_delivered {
            meter.note_program_delivery(now);
        }
        let mut events = meter.tick(&registry, now);
        if let Some(frame) = readings.frame.filter(|_| current) {
            let mix_identity = readings
                .card
                .as_deref()
                .and_then(|card| registry.get(card))
                .and_then(cerastream_core::sources::stable_identity);
            events.extend(meter.publish_program_level(frame, mix_identity, now));
        }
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
        let events = meter.begin_stream(mode, backend, Instant::now())?;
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
        for event in events {
            self.publish(event);
        }
    }

    /// Return the idle sidecar to the device around a stream stop: begin the return
    /// before teardown, and reacquire once teardown has run (`audio_meter_stream_released`,
    /// which an ordinary stop calls whether or not the pipeline reached NULL).
    pub(super) fn audio_meter_stream_stopping(&self) {
        let mut meter = self.audio_meter.lock();
        for event in meter.stream_stopping(Instant::now()) {
            self.publish(event);
        }
    }

    pub(super) fn audio_meter_stream_released(&self) {
        release_stream_meter(&self.audio_meter, &self.bus);
    }

    /// Replace the idle per-input meter targets (`set-meter-targets`). Nothing opens
    /// here: the next meter tick reconciles them.
    pub(super) fn apply_meter_targets(
        &self,
        params: SetMeterTargetsParams,
    ) -> SetMeterTargetsResult {
        let mut meter = self.audio_meter.lock();
        if meter.set_targets(&params.targets) {
            // Levels are published under this lock, so every one published before this
            // change is numbered below the fence.
            if let Some(bus) = self.bus.get() {
                bus.fence(EventTopic::AudioLevel);
            }
        }
        drop(meter);
        SetMeterTargetsResult {
            targets: params.targets,
        }
    }
}

pub(super) fn release_stream_meter(
    meter: &Mutex<super::audio_meter::AudioMeter>,
    bus: &std::sync::OnceLock<cerastream_ipc::EventBus>,
) {
    let mut meter = meter.lock();
    meter.set_streaming_device(None);
    for event in meter.stream_released(Instant::now()) {
        if let Some(bus) = bus.get() {
            bus.publish(event);
        }
    }
}
