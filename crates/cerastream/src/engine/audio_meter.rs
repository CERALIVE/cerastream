//! The engine-side coordinator that runs the always-on audio meter (ADR-0007,
//! Todo 21): it owns the pure [`AudioMeterHost`] + the live
//! [`MeterSidecarPipeline`], selects the idle ALSA device from the hotplug
//! registry, drives the lease across a stream start/stop, and turns the host's
//! [`MeterObservation`]s into `audio-level` [`Event`]s the engine publishes.
//!
//! The gst sidecar cannot coexist with the program pipeline on one ALSA handle, so
//! the engine drives the lease's acknowledged handoff around `start`/`stop`
//! ([`Engine::start_impl`]/[`Engine::stop_impl`]): the sidecar releases the device
//! before the program graph opens it, and reacquires it after teardown — the same
//! single-open discipline the video idle preview uses, but with the stricter ack
//! protocol audio needs.

use std::time::Instant;

use cerastream_core::preview::{
    AudioMeterHost, MeterObservation, MeterOwner, MeterSidecarPipeline, UnavailableReason,
};
use cerastream_core::sources::{resolve_identities, DeviceKind, DeviceRegistry, DiscoveredDevice};
use cerastream_ipc::events::{
    Event, MeterOwner as WireOwner, MeterUnavailableReason as WireReason,
};

/// The idle ALSA device the meter should sample, plus its stable identity.
struct MeterTarget {
    device: String,
    identity: Option<String>,
}

/// The live meter for one selected device.
struct Live {
    host: AudioMeterHost<MeterSidecarPipeline>,
    device: String,
}

/// The engine's always-on audio-meter coordinator. `None` live host until an ALSA
/// capture device is selected; parked/rebuilt as devices come and go.
#[derive(Default)]
pub(crate) struct AudioMeter {
    live: Option<Live>,
}

impl AudioMeter {
    /// Reconcile the selected device against the registry and advance the meter one
    /// tick, returning the `audio-level` events to publish. Only re-selects the
    /// device while idle-stable (never mid-handoff or during a live stream), so a
    /// hotplug reconcile can never corrupt an in-flight lease.
    pub(crate) fn tick(&mut self, registry: &DeviceRegistry, now: Instant) -> Vec<Event> {
        let target = select_idle_device(registry);
        self.reconcile(target, now);
        let mut events = Vec::new();
        if let Some(live) = self.live.as_mut() {
            live.host.tick(now);
            events = drain_events(&mut live.host);
        }
        events
    }

    /// The stream is starting: release the sidecar so the program graph can open
    /// the device. `Err` (typed `audio.device_busy`/`audio.start_failed`) means the
    /// caller must fail the start. `Ok` events are published by the caller.
    pub(crate) fn begin_stream(&mut self, now: Instant) -> Result<Vec<Event>, &'static str> {
        let Some(live) = self.live.as_mut() else {
            return Ok(Vec::new());
        };
        match live.host.begin_stream_handoff(now) {
            Ok(()) => Ok(drain_events(&mut live.host)),
            Err(failure) => Err(failure.as_str()),
        }
    }

    /// The program pipeline reached PLAYING (`started`) or failed to start.
    pub(crate) fn confirm_stream(&mut self, started: bool, now: Instant) -> Vec<Event> {
        self.with_host(|host| host.confirm_stream_started(started, now))
    }

    /// A stream stop began (the program pipeline is tearing down).
    pub(crate) fn stream_stopping(&mut self, now: Instant) -> Vec<Event> {
        self.with_host(|host| host.on_stream_stopping(now))
    }

    /// The program pipeline released the device (teardown complete): reacquire the
    /// idle sidecar.
    pub(crate) fn stream_released(&mut self, now: Instant) -> Vec<Event> {
        self.with_host(|host| host.on_stream_released(now))
    }

    /// The current hydration snapshot for a late `audio-level` subscriber, or
    /// `None` when no meter is configured (the server then sends no hydration).
    pub(crate) fn snapshot(&self) -> Option<Event> {
        self.live
            .as_ref()
            .map(|live| observation_to_event(&live.host.snapshot(), live.host.identity()))
    }

    /// (Re)build the live host when the selected device changes, but only while the
    /// current host is idle-stable — never mid-handoff or during a live stream.
    fn reconcile(&mut self, target: Option<MeterTarget>, now: Instant) {
        match (target, self.live.as_mut()) {
            (Some(t), Some(live)) if live.device == t.device => {}
            (Some(t), Some(live)) if live.host.is_idle_stable() && live.device != t.device => {
                self.live = build_live(&t.device, t.identity);
            }
            (Some(_), Some(_)) => {}
            (Some(t), None) => {
                self.live = build_live(&t.device, t.identity);
            }
            (None, Some(live)) if live.host.is_idle_stable() => {
                live.host.on_device_removed(now);
            }
            (None, _) => {}
        }
    }

    fn with_host(
        &mut self,
        f: impl FnOnce(&mut AudioMeterHost<MeterSidecarPipeline>),
    ) -> Vec<Event> {
        match self.live.as_mut() {
            Some(live) => {
                f(&mut live.host);
                drain_events(&mut live.host)
            }
            None => Vec::new(),
        }
    }
}

/// Realize the sidecar for `device` and wrap it in a host, opening it. On a build
/// failure the meter stays absent (a parked meter would report a phantom device).
fn build_live(device: &str, identity: Option<String>) -> Option<Live> {
    let sidecar = MeterSidecarPipeline::realize_open(device).ok()?;
    Some(Live {
        host: AudioMeterHost::new(sidecar, identity),
        device: device.to_string(),
    })
}

/// Pick the idle meter's ALSA device: the first enumerated audio device carrying an
/// `alsa_card_id`, resolved to `hw:CARD=<id>` with its stable identity. `None` when
/// no ALSA capture device is present.
fn select_idle_device(registry: &DeviceRegistry) -> Option<MeterTarget> {
    let devices: Vec<DiscoveredDevice> = registry.list().into_iter().cloned().collect();
    let identities = resolve_identities(&devices);
    devices
        .iter()
        .zip(identities.iter())
        .find_map(|(device, identity)| {
            if device.kind != DeviceKind::Audio {
                return None;
            }
            let card = device.alsa_card_id.as_deref()?;
            Some(MeterTarget {
                device: format!("hw:CARD={card}"),
                identity: identity.stable_id.clone(),
            })
        })
}

fn drain_events(host: &mut AudioMeterHost<MeterSidecarPipeline>) -> Vec<Event> {
    let identity = host.identity().map(str::to_owned);
    host.drain()
        .iter()
        .map(|obs| observation_to_event(obs, identity.as_deref()))
        .collect()
}

/// Map a host [`MeterObservation`] onto the wire `audio-level` [`Event`].
fn observation_to_event(obs: &MeterObservation, identity: Option<&str>) -> Event {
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

fn wire_owner(owner: MeterOwner) -> WireOwner {
    match owner {
        MeterOwner::Sidecar => WireOwner::Sidecar,
        MeterOwner::Streaming => WireOwner::Streaming,
    }
}

fn wire_reason(reason: UnavailableReason) -> WireReason {
    match reason {
        UnavailableReason::DeviceBusy => WireReason::DeviceBusy,
        UnavailableReason::NoDevice => WireReason::NoDevice,
        UnavailableReason::ModeNone => WireReason::ModeNone,
        UnavailableReason::Handoff => WireReason::Handoff,
    }
}
