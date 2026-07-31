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

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use cerastream_core::preview::{
    AudioLevel, AudioMeterHost, MeterObservation, MeterOwner, MeterSidecar, MeterSidecarPipeline,
    StartFailure,
};
use cerastream_core::sources::DeviceRegistry;
use cerastream_ipc::events::Event;

use super::meter_bridge::{drain_events, observation_to_event};
use super::meter_select::{alsa_card_key, select_idle_candidates, MeterTarget};

/// How long a candidate may own the ALSA handle without delivering a single sample
/// before it is demoted. Generous enough for a slow USB card to start (the sidecar's
/// own open budget is 1500 ms) and short enough that an operator sees the meter
/// settle on a working card within a couple of seconds of boot or hotplug.
const SILENT_PROBE_WINDOW: Duration = Duration::from_secs(2);

/// How long the meter stays parked once EVERY candidate has been demoted, before it
/// re-probes them all. Bounds the open/close churn of a board whose only audio card
/// is switched off, while still picking that card up on its own once it is switched
/// on — no operator action, no restart.
const SILENT_RETRY_WINDOW: Duration = Duration::from_secs(10);

/// Backstop on a launch's device reservation. The engine resolves every start it
/// begins, so this only exists for the case where it cannot — a caller killed
/// mid-launch must not strand the meter on a card it would then never reopen.
/// Comfortably above a real start (the slowest board start measured 5.0 s, and the
/// builder's own bounds sum to ~7 s) so it never truncates a live launch.
const LAUNCH_RESERVATION_MAX: Duration = Duration::from_secs(30);

/// A card claimed by an in-flight stream launch.
struct Reservation {
    device: String,
    expires_at: Instant,
}

/// How the coordinator realizes the idle sidecar for a device. Abstracted behind a
/// trait so the *selection* policy is exercised against a fake ALSA device — the
/// production path is the live `alsasrc → level → fakesink` pipeline.
pub(crate) trait SidecarFactory {
    type Sidecar: MeterSidecar;

    /// Realize and open `device` (`hw:CARD=…`), or `None` when it cannot be built.
    fn open(&mut self, device: &str) -> Option<Self::Sidecar>;
}

/// The production factory: the live gst meter sidecar.
#[derive(Default)]
pub(crate) struct GstSidecarFactory;

impl SidecarFactory for GstSidecarFactory {
    type Sidecar = MeterSidecarPipeline;

    fn open(&mut self, device: &str) -> Option<Self::Sidecar> {
        MeterSidecarPipeline::realize_open(device).ok()
    }
}

/// The live meter for one selected device.
struct Live<S: MeterSidecar> {
    host: AudioMeterHost<S>,
    device: String,
    /// When the sidecar most recently became the confirmed owner. Only time spent
    /// owning the handle counts toward [`SILENT_PROBE_WINDOW`] — time spent
    /// streaming or mid-handoff was never this device's chance to deliver a sample.
    owning_since: Option<Instant>,
}

impl<S: MeterSidecar> Live<S> {
    fn note_owner_window(&mut self, now: Instant) {
        if self.host.is_metering() {
            self.owning_since.get_or_insert(now);
        } else {
            self.owning_since = None;
        }
    }

    /// The card opened but was never triggered: it has held the handle for the whole
    /// probe window without ever delivering a sample.
    fn is_untriggered(&self, now: Instant) -> bool {
        !self.host.has_produced_level()
            && self
                .owning_since
                .is_some_and(|since| now.saturating_duration_since(since) >= SILENT_PROBE_WINDOW)
    }
}

/// The engine's always-on audio-meter coordinator. `None` live host until an ALSA
/// capture device is selected; parked/rebuilt as devices come and go.
pub(crate) struct AudioMeter<F: SidecarFactory = GstSidecarFactory> {
    factory: F,
    live: Option<Live<F::Sidecar>>,
    /// Devices that owned the handle without ever delivering a sample. Skipped while
    /// any candidate can still deliver, so one dead card never shadows a working one.
    untriggered: BTreeSet<String>,
    /// When to re-arm every demotion, set only while EVERY candidate is demoted.
    retry_at: Option<Instant>,
    /// The device the operator picked in CeraUI's audio-source selector, which the
    /// meter should try FIRST. `None` = the picker is on Auto.
    preferred: Option<String>,
    /// The ALSA device the PROGRAM pipeline opened for this session, set while a
    /// stream owns the handle. Levels metered off the program tail belong to this
    /// card, which is not necessarily the one the idle sidecar had settled on.
    streaming_device: Option<String>,
    /// The stable identity of [`Self::streaming_device`], re-resolved each tick from
    /// the same candidate list the idle meter uses.
    streaming_identity: Option<String>,
    /// The ALSA card a stream launch has claimed, from the moment the handoff begins
    /// until the launch succeeds or definitively fails. The idle meter must neither
    /// hold nor reopen it meanwhile: releasing the sidecar is only half a handoff if
    /// the very next reconcile is free to take the card straight back, and a launch
    /// racing its own meter is exactly the `audio-device-unavailable` the board saw.
    reserved: Option<Reservation>,
}

impl<F: SidecarFactory + Default> Default for AudioMeter<F> {
    fn default() -> Self {
        Self {
            factory: F::default(),
            live: None,
            untriggered: BTreeSet::new(),
            retry_at: None,
            preferred: None,
            streaming_device: None,
            streaming_identity: None,
            reserved: None,
        }
    }
}

impl<F: SidecarFactory> AudioMeter<F> {
    /// Reconcile the selected device against the registry and advance the meter one
    /// tick, returning the `audio-level` events to publish. Only re-selects the
    /// device while idle-stable (never mid-handoff or during a live stream), so a
    /// hotplug reconcile can never corrupt an in-flight lease.
    /// Point the idle meter at the device the operator selected, or back to the
    /// engine's own pick when the selector is on Auto (`None`). The preference only
    /// REORDERS candidates — [`Self::reconcile`]'s delivery-confirmation still
    /// demotes it if it cannot produce audio.
    pub(crate) fn set_preferred_device(&mut self, preferred: Option<String>) {
        if self.preferred == preferred {
            return;
        }
        self.preferred = preferred;
        // An explicit operator choice re-opens the question for every card: a
        // demotion earned under the previous ordering must not veto the new pick,
        // and the newly selected card has to earn its own probe window.
        self.untriggered.clear();
        self.retry_at = None;
    }

    /// Move the operator's selected card to the head of the candidate list. Only
    /// the ORDER changes — `reconcile` still walks the list and skips a demoted
    /// entry, so this cannot pin the meter to a card that delivers nothing.
    fn preferred_first(&self, candidates: &mut [MeterTarget]) {
        let Some(preferred) = self.preferred.as_deref() else {
            return;
        };
        let wanted = alsa_card_key(preferred);
        candidates.sort_by_key(|c| alsa_card_key(&c.device) != wanted);
    }

    /// The ALSA device the program pipeline opened for the session that is starting,
    /// or `None` once it has been released. Levels metered off the program tail are
    /// attributed to THIS card — the idle sidecar may have settled on another one
    /// (a demoted preference, ADR-0007 §10), and mislabelling them would make CeraUI
    /// suppress the operator's own audio as a foreign-card reading.
    pub(crate) fn set_streaming_device(&mut self, device: Option<String>) {
        self.streaming_device = device;
        self.streaming_identity = None;
    }

    /// Feed one program-audio `level` sample. Ignored unless the streaming leg is the
    /// lease's confirmed owner, so a sample still in flight when a stream stops can
    /// never be published against the idle sidecar.
    pub(crate) fn note_streaming_level(&mut self, level: AudioLevel, now: Instant) -> Vec<Event> {
        self.with_host(|host| host.note_streaming_level(level, now))
    }

    pub(crate) fn tick(&mut self, registry: &DeviceRegistry, now: Instant) -> Vec<Event> {
        self.expire_reservation(now);
        let mut candidates = select_idle_candidates(registry);
        self.preferred_first(&mut candidates);
        self.resolve_streaming_identity(&candidates);
        self.reconcile(&candidates, now);
        let mut events = Vec::new();
        let held_for_launch = self
            .live
            .as_ref()
            .is_some_and(|live| self.is_reserved(&live.device) && live.host.is_acquiring());
        if let Some(live) = self.live.as_mut() {
            // While the launch holds this card, the LAUNCH resolves the handoff, not
            // a timer: firing the acquire timeout here reopens the very device the
            // program pipeline is still opening, which is the race itself. The
            // reservation's own expiry is the liveness backstop.
            if !held_for_launch {
                live.host.tick(now);
            }
            live.note_owner_window(now);
            events = drain_events(&mut live.host, self.streaming_identity.as_deref());
        }
        events
    }

    fn expire_reservation(&mut self, now: Instant) {
        if self
            .reserved
            .as_ref()
            .is_some_and(|reserved| now >= reserved.expires_at)
        {
            self.reserved = None;
        }
    }

    fn resolve_streaming_identity(&mut self, candidates: &[MeterTarget]) {
        let Some(device) = self.streaming_device.as_deref() else {
            self.streaming_identity = None;
            return;
        };
        let wanted = alsa_card_key(device);
        self.streaming_identity = candidates
            .iter()
            .find(|c| alsa_card_key(&c.device) == wanted)
            .and_then(|c| c.identity.clone());
    }

    /// The stream is starting: reserve the card the program will open, then release
    /// the sidecar so the program graph can open it. `Err` (typed
    /// `audio.device_busy`/`audio.start_failed`) means the caller must fail the
    /// start. `Ok` events are published by the caller.
    ///
    /// The reservation is taken FIRST and on every path, including the one where the
    /// meter holds no sidecar at all: ordering the handoff means the launch's card is
    /// off-limits to the meter for the whole launch window, not merely closed once at
    /// the top of it.
    pub(crate) fn begin_stream(
        &mut self,
        device: Option<&str>,
        now: Instant,
    ) -> Result<Vec<Event>, &'static str> {
        self.reserved = device
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(|device| Reservation {
                device: device.to_string(),
                expires_at: now + LAUNCH_RESERVATION_MAX,
            });
        let streaming = self.streaming_identity.clone();
        if self.live.is_none() {
            return Ok(Vec::new());
        }
        let live_is_reserved = self
            .live
            .as_ref()
            .is_some_and(|live| self.is_reserved(&live.device));
        let live = self.live.as_mut().expect("checked above");
        let outcome = live.host.begin_stream_handoff(now);
        // The lease acked a release; the device layer is the one that has to agree.
        // Handing the program a card we still hold would turn our own handle into the
        // operator's `audio-device-unavailable`, so an unreleased reservation fails
        // the start closed instead of racing it.
        let unreleased = outcome.is_ok() && live_is_reserved && live.host.holds_device();
        if unreleased {
            live.host.cancel_stream_handoff(now);
        }
        let events = drain_events(&mut live.host, streaming.as_deref());
        if let Err(failure) = outcome {
            self.reserved = None;
            return Err(failure.as_str());
        }
        if unreleased {
            self.reserved = None;
            return Err(StartFailure::DeviceBusy.as_str());
        }
        Ok(events)
    }

    /// The program pipeline reached PLAYING (`started`) or failed to start. A failed
    /// start returns the card to the idle meter; a live one keeps it reserved for the
    /// session, because the program now owns it.
    pub(crate) fn confirm_stream(&mut self, started: bool, now: Instant) -> Vec<Event> {
        if !started {
            self.reserved = None;
        }
        self.with_host(|host| host.confirm_stream_started(started, now))
    }

    /// Whether `device` names the card a launch has reserved.
    fn is_reserved(&self, device: &str) -> bool {
        self.reserved
            .as_ref()
            .is_some_and(|reserved| alsa_card_key(device) == alsa_card_key(&reserved.device))
    }

    /// A stream stop began (the program pipeline is tearing down).
    pub(crate) fn stream_stopping(&mut self, now: Instant) -> Vec<Event> {
        self.with_host(|host| host.on_stream_stopping(now))
    }

    /// The program pipeline released the device (teardown complete): reacquire the
    /// idle sidecar. The reservation is dropped FIRST — the reacquire it triggers is
    /// the very open the reservation exists to forbid, and it is legal now.
    pub(crate) fn stream_released(&mut self, now: Instant) -> Vec<Event> {
        self.reserved = None;
        self.with_host(|host| host.on_stream_released(now))
    }

    /// The current hydration snapshot for a late `audio-level` subscriber, or
    /// `None` when no meter is configured (the server then sends no hydration).
    pub(crate) fn snapshot(&self) -> Option<Event> {
        self.live.as_ref().map(|live| {
            let obs = live.host.snapshot();
            observation_to_event(&obs, self.identity_for(&obs, live.host.identity()))
        })
    }

    /// A `Streaming`-owner observation names the PROGRAM's card; everything else
    /// names the sidecar's.
    fn identity_for<'a>(
        &'a self,
        obs: &MeterObservation,
        sidecar: Option<&'a str>,
    ) -> Option<&'a str> {
        match obs {
            MeterObservation::Level {
                owner: MeterOwner::Streaming,
                ..
            } => self.streaming_identity.as_deref(),
            _ => sidecar,
        }
    }

    /// (Re)build the live host when the selected device changes, but only while the
    /// current host is idle-stable — never mid-handoff or during a live stream.
    fn reconcile(&mut self, candidates: &[MeterTarget], now: Instant) {
        // A demotion lasts only as long as the device stays enumerated, so an
        // unplug/replug always earns a fresh probe.
        self.untriggered
            .retain(|device| candidates.iter().any(|c| &c.device == device));
        self.demote_untriggered_live(now);
        self.rearm_when_no_candidate_can_deliver(candidates, now);

        // A reserved card is not a candidate: a launch owns it until it resolves.
        let target = candidates
            .iter()
            .find(|c| !self.untriggered.contains(&c.device) && !self.is_reserved(&c.device));
        let reserved_live = self
            .live
            .as_ref()
            .is_some_and(|live| self.is_reserved(&live.device));
        match (target, self.live.as_mut()) {
            (Some(t), Some(live)) if live.device == t.device => {
                // Already on the wanted device. A host that parked while the device
                // was away takes the ADR's confirmation-gated re-entry rather than
                // reporting a present device as unavailable forever.
                if live.host.is_parked() && !reserved_live {
                    live.host.on_device_returned(now);
                }
            }
            (Some(t), Some(live)) if live.host.is_idle_stable() => {
                self.live = self.build_live(&t.device, t.identity.clone());
            }
            (Some(_), Some(_)) => {}
            (Some(t), None) => {
                self.live = self.build_live(&t.device, t.identity.clone());
            }
            (None, Some(live)) if live.host.is_idle_stable() => {
                live.host.on_device_removed(now);
            }
            (None, _) => {}
        }
    }

    /// Demote a device that has owned the handle for the whole probe window without
    /// delivering a sample. Gated on `is_idle_stable()` — the same window a device
    /// swap already requires — so a demotion can never land mid-handoff or while the
    /// program pipeline owns the device (ADR-0007 §5).
    fn demote_untriggered_live(&mut self, now: Instant) {
        let Some(live) = self.live.as_ref() else {
            return;
        };
        if live.host.is_idle_stable() && live.is_untriggered(now) {
            self.untriggered.insert(live.device.clone());
        }
    }

    /// Every candidate has been demoted: there is nothing to meter, so the live host
    /// parks with a reason (never a frozen level) and the whole set is re-armed after
    /// a cool-down. Re-arming is safe precisely here — no working device is being
    /// interrupted — and it is what lets a receiver switched on later be picked up.
    fn rearm_when_no_candidate_can_deliver(&mut self, candidates: &[MeterTarget], now: Instant) {
        let all_demoted = !candidates.is_empty()
            && candidates
                .iter()
                .all(|c| self.untriggered.contains(&c.device));
        if !all_demoted {
            self.retry_at = None;
            return;
        }
        match self.retry_at {
            None => self.retry_at = Some(now + SILENT_RETRY_WINDOW),
            // Dropping the host closes its ALSA handle before `reconcile` opens the
            // re-probed one, so the re-arm still holds exactly one handle. Deferred
            // while the lease is mid-handoff or the program owns the device: the
            // same idle-stable gate every other reselection uses.
            Some(at)
                if now >= at
                    && self
                        .live
                        .as_ref()
                        .is_none_or(|live| live.host.is_idle_stable()) =>
            {
                self.untriggered.clear();
                self.retry_at = None;
                self.live = None;
            }
            Some(_) => {}
        }
    }

    /// Realize the sidecar for `device` and wrap it in a host, opening it. On a
    /// build failure the meter stays absent (a parked meter would report a phantom
    /// device).
    ///
    /// Every meter-side ALSA open funnels through here, which is why the reservation
    /// is enforced here too rather than only at the call sites: one future selection
    /// path that forgets the check would silently restore the launch race.
    fn build_live(&mut self, device: &str, identity: Option<String>) -> Option<Live<F::Sidecar>> {
        if self.is_reserved(device) {
            return None;
        }
        let sidecar = self.factory.open(device)?;
        Some(Live {
            host: AudioMeterHost::new(sidecar, identity),
            device: device.to_string(),
            owning_since: None,
        })
    }

    fn with_host(&mut self, f: impl FnOnce(&mut AudioMeterHost<F::Sidecar>)) -> Vec<Event> {
        let streaming = self.streaming_identity.clone();
        match self.live.as_mut() {
            Some(live) => {
                f(&mut live.host);
                drain_events(&mut live.host, streaming.as_deref())
            }
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::fs::File;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    use cerastream_core::preview::AudioLevel;
    use cerastream_core::sources::{DiscoveredDevice, NullSink};
    use cerastream_ipc::events::MeterOwner as WireOwner;

    use super::*;

    const TICK: Duration = Duration::from_millis(200);

    /// What a fake ALSA card hands back per poll: nothing at all, the exact
    /// zero-channel sample the board's untriggered DJI receiver produced, or a real
    /// two-channel reading.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Card {
        NeverTriggers,
        ZeroChannels,
        Producing,
    }

    /// Which devices are open RIGHT NOW, shared with the factory that made them.
    /// The `opened` log answers "was it ever opened"; a launch race is about the
    /// instant of overlap, which only a live holder set can witness.
    type Held = Rc<RefCell<BTreeSet<String>>>;

    struct FakeSidecar {
        card: Card,
        open: bool,
        device: String,
        held: Held,
    }

    impl MeterSidecar for FakeSidecar {
        fn open(&mut self) -> bool {
            self.open = true;
            self.held.borrow_mut().insert(self.device.clone());
            true
        }

        fn close(&mut self) -> bool {
            self.open = false;
            self.held.borrow_mut().remove(&self.device);
            true
        }

        fn poll_level(&mut self) -> Option<AudioLevel> {
            if !self.open {
                return None;
            }
            match self.card {
                Card::NeverTriggers => None,
                Card::ZeroChannels => Some(AudioLevel::new(0, Vec::new(), Vec::new())),
                Card::Producing => Some(AudioLevel::new(0, vec![-24.0, -25.0], vec![-11.0, -12.0])),
            }
        }

        fn is_open(&self) -> bool {
            self.open
        }
    }

    /// Serves a scripted card per `hw:CARD=…` string and records every open, so a
    /// test can assert both WHICH device the meter settled on and how often it
    /// rebuilt a sidecar.
    #[derive(Default)]
    struct FakeFactory {
        cards: BTreeMap<String, Card>,
        opened: Rc<RefCell<Vec<String>>>,
        held: Held,
    }

    impl FakeFactory {
        fn with(mut self, device: &str, card: Card) -> Self {
            self.cards.insert(device.to_string(), card);
            self
        }
    }

    impl SidecarFactory for FakeFactory {
        type Sidecar = FakeSidecar;

        fn open(&mut self, device: &str) -> Option<FakeSidecar> {
            let card = *self.cards.get(device)?;
            self.opened.borrow_mut().push(device.to_string());
            self.held.borrow_mut().insert(device.to_string());
            Some(FakeSidecar {
                card,
                open: true,
                device: device.to_string(),
                held: Rc::clone(&self.held),
            })
        }
    }

    impl Drop for FakeSidecar {
        fn drop(&mut self) {
            if self.open {
                self.held.borrow_mut().remove(&self.device);
            }
        }
    }

    /// A sidecar that holds a REAL file descriptor while open, so a teardown
    /// assertion can be made at the fd boundary — the thing that actually leaked on
    /// hardware — instead of on a call count. It always delivers a sample, which is
    /// what makes `has_produced_level` sticky and demotion unable to fire.
    struct FdSidecar {
        path: PathBuf,
        handle: Option<File>,
    }

    impl MeterSidecar for FdSidecar {
        fn open(&mut self) -> bool {
            self.handle = File::open(&self.path).ok();
            self.handle.is_some()
        }

        fn close(&mut self) -> bool {
            self.handle = None;
            true
        }

        fn poll_level(&mut self) -> Option<AudioLevel> {
            self.handle
                .as_ref()
                .map(|_| AudioLevel::new(0, vec![-24.0, -25.0], vec![-11.0, -12.0]))
        }

        fn is_open(&self) -> bool {
            self.handle.is_some()
        }
    }

    struct FdFactory {
        path: PathBuf,
    }

    impl SidecarFactory for FdFactory {
        type Sidecar = FdSidecar;

        fn open(&mut self, _device: &str) -> Option<FdSidecar> {
            let mut sidecar = FdSidecar {
                path: self.path.clone(),
                handle: None,
            };
            sidecar.open().then_some(sidecar)
        }
    }

    /// How many of this process's open fds resolve to `path` — the same evidence that
    /// proved the hardware leak (`/proc/<pid>/fd/31 -> /dev/snd/pcmC5D0c (deleted)`).
    fn open_fd_count(path: &Path) -> usize {
        let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
            return 0;
        };
        entries
            .filter_map(Result::ok)
            .filter(|e| std::fs::read_link(e.path()).is_ok_and(|target| target == path))
            .count()
    }

    /// A scratch file standing in for the ALSA capture node, plus a meter wired to it.
    fn fd_meter(tag: &str) -> (AudioMeter<FdFactory>, PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("cerastream-meter-fd-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let node = dir.join("pcm-capture");
        std::fs::write(&node, b"pcm").expect("scratch capture node");
        let node = node.canonicalize().expect("canonical scratch path");
        let meter = AudioMeter {
            factory: FdFactory { path: node.clone() },
            live: None,
            untriggered: BTreeSet::new(),
            retry_at: None,
            preferred: None,
            streaming_device: None,
            streaming_identity: None,
            reserved: None,
        };
        (meter, node, dir)
    }

    fn meter(factory: FakeFactory) -> (AudioMeter<FakeFactory>, Rc<RefCell<Vec<String>>>) {
        let opened = Rc::clone(&factory.opened);
        (
            AudioMeter {
                factory,
                live: None,
                untriggered: BTreeSet::new(),
                retry_at: None,
                preferred: None,
                streaming_device: None,
                streaming_identity: None,
                reserved: None,
            },
            opened,
        )
    }

    /// Two working cards; the second is the one the operator selected.
    fn two_live_cards() -> FakeFactory {
        FakeFactory::default()
            .with("hw:CARD=MINI", Card::Producing)
            .with("hw:CARD=usbaudio", Card::Producing)
    }

    fn run(
        meter: &mut AudioMeter<FakeFactory>,
        registry: &DeviceRegistry,
        t0: Instant,
    ) -> Vec<Event> {
        let mut events = Vec::new();
        for i in 0..40 {
            events.extend(meter.tick(registry, t0 + TICK * i));
        }
        events
    }

    /// A registry committing immediately (zero debounce), so a test controls
    /// enumeration ORDER through the device ids the `BTreeMap` sorts on.
    fn registry(cards: &[(&str, &str)], now: Instant) -> DeviceRegistry {
        let mut r = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
        for (id, card) in cards {
            r.observe_added(
                DiscoveredDevice::audio(card, id).with_alsa_card_id(card),
                now,
            );
        }
        r.flush(now);
        r
    }

    fn meter_and_held(
        factory: FakeFactory,
    ) -> (AudioMeter<FakeFactory>, Rc<RefCell<Vec<String>>>, Held) {
        let held = Rc::clone(&factory.held);
        let (meter, opened) = meter(factory);
        (meter, opened, held)
    }

    const DJI: &str = "hw:CARD=DJIPocket3";

    /// The board's own failure, as a fixture. The idle meter holds the DJI receiver,
    /// the operator starts a stream that needs the same card, and the meter is ticked
    /// throughout the launch — including past the lease's 3 s acquire bound, which
    /// every real board start (4.7 s, 5.0 s measured) runs past.
    ///
    /// Pre-fix the acquire timeout fired mid-launch and reopened the sidecar, and the
    /// program's ALSA pre-flight then failed `audio-device-unavailable` against our
    /// OWN handle.
    #[test]
    fn the_launch_card_is_never_retaken_while_the_start_is_in_flight() {
        let t0 = Instant::now();
        let registry = registry(&[("a-dji", "DJIPocket3")], t0);
        let (mut meter, opened, held) =
            meter_and_held(FakeFactory::default().with(DJI, Card::Producing));

        meter.tick(&registry, t0);
        assert!(
            held.borrow().contains(DJI),
            "the idle meter holds the card before the launch"
        );

        meter
            .begin_stream(Some(DJI), t0)
            .expect("the handoff releases the card");
        assert!(
            !held.borrow().contains(DJI),
            "the handoff must release before the program opens, not race it"
        );

        for i in 1..40 {
            meter.tick(&registry, t0 + TICK * i);
            assert!(
                !held.borrow().contains(DJI),
                "the meter retook the launch's card {} ms into a start that has not resolved",
                (TICK * i).as_millis()
            );
        }
        assert_eq!(
            *opened.borrow(),
            vec![DJI.to_string()],
            "one open, taken before the launch and never repeated during it"
        );
    }

    /// The other half of the same race: a meter holding NO sidecar has nothing to
    /// release, so a bare release is a no-op and the next reconcile is free to claim
    /// the very card the launch is opening. Reachable on hardware whenever the meter
    /// has just parked or re-armed its demotions.
    #[test]
    fn a_meter_with_no_sidecar_never_claims_the_launch_card() {
        let t0 = Instant::now();
        let registry = registry(&[("a-dji", "DJIPocket3")], t0);
        let (mut meter, opened, held) =
            meter_and_held(FakeFactory::default().with(DJI, Card::Producing));

        meter
            .begin_stream(Some(DJI), t0)
            .expect("no sidecar, nothing to release");

        for i in 1..20 {
            meter.tick(&registry, t0 + TICK * i);
            assert!(
                !held.borrow().contains(DJI),
                "the meter claimed the launch's card {} ms into the start",
                (TICK * i).as_millis()
            );
        }
        assert!(
            opened.borrow().is_empty(),
            "a reserved card is not a candidate, so it is never opened"
        );
    }

    #[test]
    fn a_failed_launch_returns_the_card_to_the_idle_meter() {
        let t0 = Instant::now();
        let registry = registry(&[("a-dji", "DJIPocket3")], t0);
        let (mut meter, _opened, held) =
            meter_and_held(FakeFactory::default().with(DJI, Card::Producing));

        meter.tick(&registry, t0);
        meter.begin_stream(Some(DJI), t0).expect("released");
        meter.confirm_stream(false, t0);

        assert!(
            held.borrow().contains(DJI),
            "a definitively failed launch lifts the reservation immediately"
        );
    }

    #[test]
    fn a_stopped_stream_returns_the_card_to_the_idle_meter() {
        let t0 = Instant::now();
        let registry = registry(&[("a-dji", "DJIPocket3")], t0);
        let (mut meter, _opened, held) =
            meter_and_held(FakeFactory::default().with(DJI, Card::Producing));

        meter.tick(&registry, t0);
        meter.begin_stream(Some(DJI), t0).expect("released");
        meter.set_streaming_device(Some(DJI.to_string()));
        meter.confirm_stream(true, t0);
        assert!(
            !held.borrow().contains(DJI),
            "the program owns the card for the whole session"
        );

        meter.stream_stopping(t0 + TICK);
        meter.stream_released(t0 + TICK * 2);
        assert!(
            held.borrow().contains(DJI),
            "the idle meter takes the card back once the program has released it"
        );
    }

    /// The reservation must not outlive a caller that dies mid-launch: a permanently
    /// reserved card would be a permanently dead meter.
    #[test]
    fn an_abandoned_launch_reservation_expires_and_the_meter_recovers() {
        let t0 = Instant::now();
        let registry = registry(&[("a-dji", "DJIPocket3")], t0);
        let (mut meter, _opened, held) =
            meter_and_held(FakeFactory::default().with(DJI, Card::Producing));

        meter
            .begin_stream(Some(DJI), t0)
            .expect("no sidecar, nothing to release");
        meter.tick(&registry, t0 + LAUNCH_RESERVATION_MAX - TICK);
        assert!(
            !held.borrow().contains(DJI),
            "still reserved right up to the backstop"
        );

        meter.tick(&registry, t0 + LAUNCH_RESERVATION_MAX);
        assert!(
            held.borrow().contains(DJI),
            "the backstop returns the card to the meter when no launch ever resolves"
        );
    }

    /// The identity + channel count of the last real level in a batch of events.
    fn last_level(events: &[Event]) -> Option<(Option<String>, u8)> {
        events.iter().rev().find_map(|e| match e {
            Event::AudioLevel {
                source: Some(source),
                channels: Some(channels),
                ..
            } => Some((source.identity.clone(), *channels)),
            _ => None,
        })
    }

    /// Every `(owner, identity)` pair the batch published a real level for.
    fn streaming_levels(events: &[Event]) -> Vec<(WireOwner, Option<String>)> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::AudioLevel {
                    source: Some(source),
                    channels: Some(_),
                    ..
                } => Some((source.owner, source.identity.clone())),
                _ => None,
            })
            .filter(|(owner, _)| *owner == WireOwner::Streaming)
            .collect()
    }

    /// Drive the coordinator through a go-live handoff onto `device`.
    fn go_live(
        meter: &mut AudioMeter<FakeFactory>,
        registry: &DeviceRegistry,
        device: &str,
        t0: Instant,
    ) {
        meter.tick(registry, t0);
        meter
            .begin_stream(Some(device), t0)
            .expect("sidecar released");
        meter.set_streaming_device(Some(device.to_string()));
        meter.confirm_stream(true, t0);
    }

    fn is_unavailable(event: &Event) -> bool {
        matches!(
            event,
            Event::AudioLevel {
                unavailable: Some(true),
                ..
            }
        )
    }

    /// The board bug (evidence: topup-deploy 2026-07-25 §7). Two cards are present;
    /// the FIRST-enumerated one opens but never triggers (a wireless receiver with
    /// its transmitter off) while the second delivers real audio. The meter must end
    /// up reporting the second card, not park silently on the first.
    #[test]
    fn a_first_candidate_that_never_delivers_a_sample_yields_to_one_that_does() {
        let t0 = Instant::now();
        let registry = registry(&[("a-mini", "MINI"), ("b-usb", "usbaudio")], t0);
        let (mut meter, opened) = meter(
            FakeFactory::default()
                .with("hw:CARD=MINI", Card::NeverTriggers)
                .with("hw:CARD=usbaudio", Card::Producing),
        );

        let mut levels = Vec::new();
        for i in 0..40 {
            levels.extend(meter.tick(&registry, t0 + TICK * i));
        }

        assert_eq!(
            last_level(&levels),
            Some((Some("card:usbaudio".to_string()), 2)),
            "the meter must settle on the card that actually delivers samples, got {levels:?}"
        );
        assert!(
            opened.borrow().contains(&"hw:CARD=usbaudio".to_string()),
            "the producing card was never opened: {:?}",
            opened.borrow()
        );
    }

    /// The exact wire symptom from the board: a single `Level` with zero channels,
    /// then permanent silence. A reading with no channels is not a reading — the
    /// meter must say `unavailable` instead of publishing it.
    #[test]
    fn a_card_that_never_triggers_reports_unavailable_not_a_zero_channel_level() {
        let t0 = Instant::now();
        let registry = registry(&[("a-mini", "MINI")], t0);
        let (mut meter, _) = meter(FakeFactory::default().with("hw:CARD=MINI", Card::ZeroChannels));

        let mut events = Vec::new();
        for i in 0..40 {
            events.extend(meter.tick(&registry, t0 + TICK * i));
        }

        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::AudioLevel {
                    channels: Some(0),
                    ..
                }
            )),
            "a zero-channel level is never a real reading, got {events:?}"
        );
        assert!(
            events.iter().any(is_unavailable),
            "a card that never delivers must be reported unavailable, got {events:?}"
        );
    }

    /// ADR-0007 §5: a reselection may only land in the idle-stable window. A silent
    /// first candidate must NOT be swapped out from under a live stream — the
    /// program pipeline owns the ALSA handle there, and rebuilding a sidecar would
    /// double-open it.
    #[test]
    fn a_silent_candidate_is_never_swapped_while_the_stream_owns_the_device() {
        let t0 = Instant::now();
        let registry = registry(&[("a-mini", "MINI"), ("b-usb", "usbaudio")], t0);
        let (mut meter, opened) = meter(
            FakeFactory::default()
                .with("hw:CARD=MINI", Card::NeverTriggers)
                .with("hw:CARD=usbaudio", Card::Producing),
        );

        meter.tick(&registry, t0);
        meter
            .begin_stream(Some("hw:CARD=MINI"), t0)
            .expect("sidecar released");
        meter.confirm_stream(true, t0);

        for i in 1..40 {
            meter.tick(&registry, t0 + TICK * i);
        }

        assert_eq!(
            *opened.borrow(),
            vec!["hw:CARD=MINI".to_string()],
            "no sidecar may be built while the program pipeline owns the device"
        );
    }

    /// Wave-H drill (Todos 40/41): the working card is unplugged and replugged. The
    /// meter reports `unavailable` while it is gone and resumes real levels on its
    /// return, without an operator action.
    #[test]
    fn a_replugged_card_resumes_metering() {
        let t0 = Instant::now();
        let present = registry(&[("a-mini", "MINI"), ("b-usb", "usbaudio")], t0);
        let unplugged = registry(&[("a-mini", "MINI")], t0);
        let (mut meter, _) = meter(
            FakeFactory::default()
                .with("hw:CARD=MINI", Card::NeverTriggers)
                .with("hw:CARD=usbaudio", Card::Producing),
        );

        for i in 0..40 {
            meter.tick(&present, t0 + TICK * i);
        }
        let mut gone = Vec::new();
        for i in 40..60 {
            gone.extend(meter.tick(&unplugged, t0 + TICK * i));
        }
        assert!(
            gone.iter().any(is_unavailable),
            "unplugging the metered card must report unavailable, got {gone:?}"
        );

        let mut back = Vec::new();
        for i in 60..100 {
            back.extend(meter.tick(&present, t0 + TICK * i));
        }
        assert_eq!(
            last_level(&back),
            Some((Some("card:usbaudio".to_string()), 2)),
            "the meter must resume on the replugged card, got {back:?}"
        );
    }

    /// The board bug this change fixes (live QA, 2026-07-25): the operator selected
    /// the RØDE in the audio-source picker, both cards were healthy, and the meter
    /// still reported the DJI because it enumerates first. Enumeration order must
    /// not outrank an explicit operator choice.
    #[test]
    fn the_operator_selected_card_is_metered_over_an_earlier_enumerated_one() {
        let t0 = Instant::now();
        let registry = registry(&[("a-mini", "MINI"), ("b-usb", "usbaudio")], t0);

        let (mut auto, _) = meter(two_live_cards());
        assert_eq!(
            last_level(&run(&mut auto, &registry, t0)),
            Some((Some("card:MINI".to_string()), 2)),
            "baseline: with the picker on Auto the engine keeps its enumeration-order pick"
        );

        let (mut picked, opened) = meter(two_live_cards());
        picked.set_preferred_device(Some("hw:CARD=usbaudio".to_string()));
        let levels = run(&mut picked, &registry, t0);

        assert_eq!(
            last_level(&levels),
            Some((Some("card:usbaudio".to_string()), 2)),
            "the meter must follow the operator's audio-source selection, got {levels:?}"
        );
        assert_eq!(
            *opened.borrow(),
            vec!["hw:CARD=usbaudio".to_string()],
            "the selected card is opened directly — the unselected one is never probed"
        );
    }

    /// PR #71's contract survives the preference: a selected card that opens but
    /// never clocks a sample is STILL demoted, so an operator who picks a
    /// powered-off receiver gets a working meter rather than a permanently dead one.
    #[test]
    fn an_operator_selected_card_that_never_delivers_is_still_demoted() {
        let t0 = Instant::now();
        let registry = registry(&[("a-mini", "MINI"), ("b-usb", "usbaudio")], t0);
        let (mut meter, _) = meter(
            FakeFactory::default()
                .with("hw:CARD=MINI", Card::NeverTriggers)
                .with("hw:CARD=usbaudio", Card::Producing),
        );
        meter.set_preferred_device(Some("hw:CARD=MINI".to_string()));

        let levels = run(&mut meter, &registry, t0);

        assert_eq!(
            last_level(&levels),
            Some((Some("card:usbaudio".to_string()), 2)),
            "a preference is not a pin — a card that cannot deliver must still yield, got {levels:?}"
        );
    }

    /// Returning the picker to Auto hands selection back to the engine, and a
    /// preference naming a card that is not present is simply inert.
    #[test]
    fn clearing_or_missing_a_preference_falls_back_to_the_engines_own_pick() {
        let t0 = Instant::now();
        let registry = registry(&[("a-mini", "MINI"), ("b-usb", "usbaudio")], t0);

        let (mut cleared, _) = meter(two_live_cards());
        cleared.set_preferred_device(Some("hw:CARD=usbaudio".to_string()));
        run(&mut cleared, &registry, t0);
        cleared.set_preferred_device(None);
        assert_eq!(
            last_level(&run(&mut cleared, &registry, t0 + TICK * 40)),
            Some((Some("card:MINI".to_string()), 2)),
            "Auto must restore the engine's own delivery-based pick"
        );

        let (mut absent, _) = meter(two_live_cards());
        absent.set_preferred_device(Some("hw:CARD=ghost".to_string()));
        assert_eq!(
            last_level(&run(&mut absent, &registry, t0)),
            Some((Some("card:MINI".to_string()), 2)),
            "a preference for an unplugged card must not silence the meter"
        );
    }

    /// CeraUI resolves the selector to `hw:CARD=<id>`, but the same card is spelled
    /// several ways in ALSA. Matching keys on the card identity, never the literal.
    #[test]
    fn a_preference_matches_the_card_identity_not_the_literal_device_string() {
        let t0 = Instant::now();
        let registry = registry(&[("a-mini", "MINI"), ("b-usb", "usbaudio")], t0);

        for spelling in ["usbaudio", "plughw:CARD=usbaudio", "hw:CARD=usbaudio,DEV=0"] {
            let (mut meter, _) = meter(two_live_cards());
            meter.set_preferred_device(Some(spelling.to_string()));
            assert_eq!(
                last_level(&run(&mut meter, &registry, t0)),
                Some((Some("card:usbaudio".to_string()), 2)),
                "{spelling:?} names the same card as hw:CARD=usbaudio"
            );
        }
    }

    /// FU-41-A (30-min RØDE soak, 2026-07-26): the coordinator published NOTHING on
    /// `audio-level` for a whole live session — the lease routed the streaming leg
    /// but nothing ever fed it, so the operator lost level monitoring for exactly the
    /// period it matters. Program-tail samples must reach the wire as real levels.
    #[test]
    fn program_audio_levels_are_published_throughout_a_live_session() {
        let t0 = Instant::now();
        let registry = registry(&[("b-usb", "usbaudio")], t0);
        let (mut meter, _) =
            meter(FakeFactory::default().with("hw:CARD=usbaudio", Card::Producing));
        go_live(&mut meter, &registry, "hw:CARD=usbaudio", t0);

        let mut published = Vec::new();
        for i in 1..40 {
            let now = t0 + TICK * i;
            published.extend(meter.note_streaming_level(
                AudioLevel::new(0, vec![-18.0, -20.0], vec![-9.0, -11.0]),
                now,
            ));
            published.extend(meter.tick(&registry, now));
        }

        let levels = streaming_levels(&published);
        assert!(
            levels.len() >= 30,
            "the meter must publish streaming levels for the whole session, got {} in {published:?}",
            levels.len()
        );
        assert!(
            !published.iter().any(is_unavailable),
            "a delivering program leg must never report a gap, got {published:?}"
        );
    }

    /// The published level must name the card the PROGRAM opened. CeraUI drops a
    /// level whose identity is not the operator's selected card (its foreign-card
    /// gate), so mislabelling a streaming level as the sidecar's card would suppress
    /// the operator's own audio on a board where the two differ.
    #[test]
    fn a_streaming_level_names_the_card_the_program_opened() {
        let t0 = Instant::now();
        let registry = registry(&[("a-mini", "MINI"), ("b-usb", "usbaudio")], t0);
        let (mut meter, _) = meter(two_live_cards());
        // The idle sidecar settles on MINI (enumeration order, picker on Auto) while
        // the program is started against the OTHER card.
        go_live(&mut meter, &registry, "plughw:CARD=usbaudio,DEV=0", t0);

        let mut published = Vec::new();
        for i in 1..10 {
            let now = t0 + TICK * i;
            published.extend(meter.tick(&registry, now));
            published.extend(
                meter.note_streaming_level(AudioLevel::new(0, vec![-12.0], vec![-6.0]), now),
            );
        }

        assert_eq!(
            streaming_levels(&published).last(),
            Some(&(WireOwner::Streaming, Some("card:usbaudio".to_string()))),
            "a streaming level names the program's card, not the idle sidecar's, got {published:?}"
        );
    }

    /// Releasing the device clears the program attribution, so the next idle level
    /// cannot inherit a stale streaming identity.
    #[test]
    fn releasing_the_stream_clears_the_program_attribution() {
        let t0 = Instant::now();
        let registry = registry(&[("b-usb", "usbaudio")], t0);
        let (mut meter, _) =
            meter(FakeFactory::default().with("hw:CARD=usbaudio", Card::Producing));
        go_live(&mut meter, &registry, "hw:CARD=usbaudio", t0);
        meter.stream_stopping(t0);
        meter.set_streaming_device(None);
        meter.stream_released(t0);

        let levels = run(&mut meter, &registry, t0 + TICK);
        assert_eq!(
            last_level(&levels),
            Some((Some("card:usbaudio".to_string()), 2)),
            "the idle sidecar resumes on its own card, got {levels:?}"
        );
        assert!(
            streaming_levels(&levels).is_empty(),
            "no level is attributed to the streaming leg once it released, got {levels:?}"
        );
    }

    /// ADR-0007 §5 again: the preference is a selection policy above the lease, so a
    /// selection made mid-stream may not rebuild a sidecar while the program
    /// pipeline owns the ALSA handle.
    #[test]
    fn a_preference_set_mid_stream_never_reopens_the_device() {
        let t0 = Instant::now();
        let registry = registry(&[("a-mini", "MINI"), ("b-usb", "usbaudio")], t0);
        let (mut meter, opened) = meter(two_live_cards());

        meter.tick(&registry, t0);
        meter
            .begin_stream(Some("hw:CARD=MINI"), t0)
            .expect("sidecar released");
        meter.confirm_stream(true, t0);
        meter.set_preferred_device(Some("hw:CARD=usbaudio".to_string()));

        for i in 1..40 {
            meter.tick(&registry, t0 + TICK * i);
        }

        assert_eq!(
            *opened.borrow(),
            vec!["hw:CARD=MINI".to_string()],
            "no sidecar may be built while the program pipeline owns the device"
        );
    }

    /// The hardware leak (F16), asserted at the fd boundary: a card that DELIVERED
    /// audio and was then unplugged must not leave its capture handle open.
    ///
    /// Delivery matters — it is what made this leak invisible. `has_produced_level`
    /// is sticky, so the delivery-confirmation demotion that would eventually drop a
    /// dead sidecar can never fire for a card that once worked. On the board the
    /// handle survived three re-enumerations: `fd/31 -> /dev/snd/pcmC5D0c (deleted)`,
    /// inode 844, while the live recreated node was inode 930.
    #[test]
    fn a_vanished_card_that_had_delivered_audio_closes_its_capture_fd() {
        let (mut meter, node, dir) = fd_meter("vanish");
        let t0 = Instant::now();

        let present = registry(&[("audio0", "DJIPocket3")], t0);
        meter.tick(&present, t0);
        meter.tick(&present, t0 + TICK);

        assert!(
            meter
                .live
                .as_ref()
                .is_some_and(|live| live.host.has_produced_level()),
            "the card must have delivered a sample, or the leak condition is not modelled",
        );
        assert_eq!(
            open_fd_count(&node),
            1,
            "the idle sidecar holds exactly one capture fd while metering",
        );

        let gone = registry(&[], t0 + TICK * 2);
        meter.tick(&gone, t0 + TICK * 2);

        assert_eq!(
            open_fd_count(&node),
            0,
            "the capture fd must be CLOSED once the device is gone, not pinned for the \
             life of the process",
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The other half of the fix: the meter re-acquires the card when it comes back,
    /// so the reconnected device is metered again instead of reporting a dead handle
    /// as healthy (the mechanism behind the `Meter unavailable` symptom, F14).
    #[test]
    fn a_returning_card_reopens_the_capture_fd() {
        let (mut meter, node, dir) = fd_meter("return");
        let t0 = Instant::now();

        let present = registry(&[("audio0", "DJIPocket3")], t0);
        meter.tick(&present, t0);
        meter.tick(&present, t0 + TICK);
        assert_eq!(open_fd_count(&node), 1, "metering the card");

        let gone = registry(&[], t0 + TICK * 2);
        meter.tick(&gone, t0 + TICK * 2);
        assert_eq!(open_fd_count(&node), 0, "released while absent");

        // Re-enumerated under the same ALSA card id, exactly as the board saw it.
        let back = registry(&[("audio0", "DJIPocket3")], t0 + TICK * 3);
        meter.tick(&back, t0 + TICK * 3);

        assert_eq!(
            open_fd_count(&node),
            1,
            "the returning card is re-opened, so the meter comes back to life",
        );
        assert!(
            meter
                .live
                .as_ref()
                .is_some_and(|live| live.host.is_metering()),
            "and the lease is metering again, not parked on a dead handle",
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
