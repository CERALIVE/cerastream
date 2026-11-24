//! While a program is in flight no meter capture opens a card it may need, whichever
//! path would open it (ADR-0007 section 14). A competing event is injected at every
//! engine step of a start, a session and a stop, before and after that step's own call,
//! and the meter must recover once the program released.
use super::lease::SlowReleaseFactory;
use super::*;

/// The launch and teardown backstops (ADR-0007 section 5.2).
const BACKSTOP: Duration = Duration::from_secs(30);

const CARDS: [(&str, &str); 3] = [
    ("a-usb", "usbaudio"),
    ("b-mini", "MINI"),
    ("c-codec", "es8316"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Call {
    Start,
    Playing,
    Stop,
    Released,
}

/// One whole flight: a launch past the lease's 3 s acquire bound, a session past the
/// 10 s silent retry window and a teardown past the lease's 1.5 s restore bound.
const FLIGHT: [(u32, Call); 4] = [
    (5, Call::Start),
    (23, Call::Playing),
    (83, Call::Stop),
    (95, Call::Released),
];

/// Longer than the acquire bound: a lease left mid-launch recovers on that timer.
const RECOVERY: u32 = 20;

/// Each way a start names what it opens: a card, a mix by its primary's registry id,
/// and a network program that names none.
fn rows() -> [(&'static str, MeterMode); 3] {
    [
        ("card", MeterMode::Device(USB.to_string())),
        ("mix", MeterMode::Device("a-usb".to_string())),
        ("embedded", MeterMode::ProgramAudio),
    ]
}

struct Rig {
    meter: AudioMeter<FakeFactory>,
    devices: DeviceRegistry,
    t0: Instant,
    ticks: u32,
    /// What the program opens its cards through.
    program: AudioBackend,
    held: Rc<RefCell<BTreeSet<String>>>,
    routes: Rc<RefCell<Vec<(AudioBackend, String)>>>,
    reopens: Rc<Cell<usize>>,
    /// The opens counted when the program in flight took its cards.
    in_flight: Option<usize>,
}

impl Rig {
    fn new(backend: AudioBackend, card: Card) -> Self {
        let t0 = Instant::now();
        let factory = [USB, MINI, CODEC, HDMI]
            .into_iter()
            .fold(FakeFactory::default(), |factory, device| {
                factory.with(device, card)
            });
        Self {
            held: Rc::clone(&factory.held),
            routes: Rc::clone(&factory.routes),
            reopens: Rc::clone(&factory.open_calls),
            meter: AudioMeter::with_factory(backend, factory),
            devices: registry(&CARDS, t0),
            t0,
            ticks: 0,
            program: backend,
            in_flight: None,
        }
    }

    fn now(&self) -> Instant {
        self.t0 + TICK * self.ticks
    }

    fn tick(&mut self) -> Vec<Event> {
        let events = self.meter.tick(&self.devices, self.now());
        self.ticks += 1;
        events
    }

    fn run(&mut self, steps: u32) {
        for _ in 0..steps {
            self.tick();
        }
    }

    /// Every open that takes a card from the program: any capture beside an ALSA
    /// program, an ALSA capture beside any program.
    fn opens(&self) -> usize {
        let routes = self.routes.borrow();
        match self.program {
            AudioBackend::Alsa => routes.len() + self.reopens.get(),
            AudioBackend::Pipewire => routes
                .iter()
                .filter(|(backend, _)| *backend == AudioBackend::Alsa)
                .count(),
        }
    }

    fn holds_a_card(&self) -> bool {
        !self.held.borrow().is_empty()
    }

    fn take_off(&mut self) {
        self.in_flight = Some(self.opens());
    }

    fn check(&self, context: &impl std::fmt::Debug) {
        let Some(opens) = self.in_flight else {
            return;
        };
        assert_eq!(
            self.opens(),
            opens,
            "{context:?}: opened under the program: {:?}",
            self.routes.borrow().last()
        );
        if self.program == AudioBackend::Alsa {
            assert!(
                !self.holds_a_card(),
                "{context:?}: held under the program: {:?}",
                self.held.borrow()
            );
        }
    }

    fn call(&mut self, call: Call, row: &MeterMode) {
        let now = self.now();
        match call {
            Call::Start => {
                self.meter
                    .begin_stream(row, now)
                    .expect("every capture is released");
                self.take_off();
            }
            Call::Playing => {
                self.meter
                    .set_streaming_device(row.alsa_device().map(str::to_string));
                self.meter.confirm_stream(true, now);
            }
            Call::Stop => {
                self.meter.stream_stopping(now);
            }
            Call::Released => {
                self.in_flight = None;
                self.meter.set_streaming_device(None);
                self.meter.stream_released(now);
            }
        }
    }
}

fn preference() -> Rig {
    Rig::new(AudioBackend::Alsa, Card::Producing)
}

fn no_sidecar() -> Rig {
    let mut rig = preference();
    unplug(&mut rig);
    rig
}

fn parked() -> Rig {
    let mut rig = preference();
    rig.run(2);
    unplug(&mut rig);
    rig.run(2);
    assert!(!rig.holds_a_card(), "the parked host released its card");
    rig
}

fn all_silent() -> Rig {
    let mut rig = Rig::new(AudioBackend::Alsa, Card::NeverTriggers);
    rig.run(40);
    rig
}

fn targets() -> Rig {
    let mut rig = preference();
    set_targets(&mut rig);
    rig
}

fn pipewire_with_an_alsa_target() -> Rig {
    let mut rig = Rig::new(AudioBackend::Pipewire, Card::Producing);
    set_targets_and_alsa_hdmi(&mut rig);
    rig
}

fn pipewire_preference() -> Rig {
    Rig::new(AudioBackend::Pipewire, Card::Producing)
}

fn set_targets(rig: &mut Rig) {
    rig.meter
        .set_targets(&[target("a", USB), target("b", MINI)]);
}

fn set_targets_and_alsa_hdmi(rig: &mut Rig) {
    rig.meter
        .set_targets(&[target("a", USB), alsa_target("h", HDMI)]);
}

fn replace_targets(rig: &mut Rig) {
    rig.meter
        .set_targets(&[target("a", MINI), alsa_target("c", CODEC)]);
}

fn clear_targets(rig: &mut Rig) {
    rig.meter.set_targets(&[]);
}

fn prefer_another_card(rig: &mut Rig) {
    rig.meter.set_preferred_device(Some(MINI.to_string()));
}

fn unplug(rig: &mut Rig) {
    rig.devices = registry(&[], rig.now());
}

fn plug(rig: &mut Rig) {
    rig.devices = registry(&CARDS, rig.now());
}

fn to_pipewire(rig: &mut Rig) {
    rig.meter.reconfigure_backend(AudioBackend::Pipewire);
}

fn to_alsa(rig: &mut Rig) {
    rig.meter.reconfigure_backend(AudioBackend::Alsa);
}

/// Run `calls` once per row and injection point, applying `competitor` on consecutive
/// steps from that point.
fn compete_from(from: u32, setup: fn() -> Rig, calls: &[(u32, Call)], competitor: &[fn(&mut Rig)]) {
    let last = calls.last().expect("a flight").0;
    for (name, row) in rows() {
        for at in from..=last + 2 {
            for before in [true, false] {
                if (at, before) == (from, true) && from > 0 {
                    continue;
                }
                let mut rig = setup();
                for step in 0..=last + RECOVERY {
                    let context = (name, at, before, step);
                    let apply = step
                        .checked_sub(at)
                        .and_then(|index| competitor.get(usize::try_from(index).ok()?));
                    if let (true, Some(apply)) = (before, apply) {
                        apply(&mut rig);
                        rig.check(&context);
                    }
                    for (_, call) in calls.iter().filter(|(due, _)| *due == step) {
                        rig.call(*call, &row);
                        rig.check(&context);
                    }
                    if let (false, Some(apply)) = (before, apply) {
                        apply(&mut rig);
                        rig.check(&context);
                    }
                    rig.tick();
                    rig.check(&context);
                }
                assert!(
                    rig.holds_a_card(),
                    "{:?}: the meter recovers after release",
                    (name, at, before)
                );
            }
        }
    }
}

fn compete(setup: fn() -> Rig, competitor: &[fn(&mut Rig)]) {
    compete_from(0, setup, &FLIGHT, competitor);
}

#[test]
fn clearing_the_targets_opens_no_card_under_a_program() {
    compete(targets, &[clear_targets]);
}

#[test]
fn clearing_and_restoring_the_targets_opens_no_card_under_a_program() {
    compete(targets, &[clear_targets, set_targets]);
}

#[test]
fn replacing_the_targets_opens_no_card_under_a_program() {
    compete(targets, &[replace_targets]);
}

#[test]
fn targets_set_over_the_preference_open_no_card_under_a_program() {
    compete(preference, &[set_targets]);
}

#[test]
fn targets_set_then_cleared_over_the_preference_open_no_card_under_a_program() {
    compete(preference, &[set_targets, clear_targets]);
}

#[test]
fn a_replugged_target_opens_no_card_under_a_program() {
    compete(targets, &[unplug, plug]);
}

#[test]
fn a_new_preference_opens_no_card_under_a_program() {
    compete(preference, &[prefer_another_card]);
}

#[test]
fn a_replugged_preference_opens_no_card_under_a_program() {
    compete(preference, &[unplug, plug]);
}

#[test]
fn a_meter_without_a_sidecar_opens_no_plugged_card_under_a_program() {
    compete(no_sidecar, &[plug]);
}

#[test]
fn a_parked_preference_reopens_no_returning_card_under_a_program() {
    compete(parked, &[plug]);
}

#[test]
fn a_silent_rearm_opens_no_card_under_a_program() {
    compete(all_silent, &[prefer_another_card]);
}

/// The backend may change under a program that keeps the cards it opened. Injected from
/// the start on: before it, the change picks the program's own backend.
#[test]
fn a_backend_change_opens_no_target_under_an_alsa_program() {
    compete_from(FLIGHT[0].0, targets, &FLIGHT, &[to_pipewire]);
}

#[test]
fn a_backend_change_opens_no_preference_under_an_alsa_program() {
    compete_from(FLIGHT[0].0, preference, &FLIGHT, &[to_pipewire]);
}

#[test]
fn a_backend_change_opens_no_alsa_card_under_a_pipewire_program() {
    compete_from(FLIGHT[0].0, pipewire_preference, &FLIGHT, &[to_alsa]);
    compete_from(
        FLIGHT[0].0,
        pipewire_with_an_alsa_target,
        &FLIGHT,
        &[to_alsa],
    );
}

#[test]
fn an_alsa_target_opens_no_card_under_a_pipewire_program() {
    compete(
        pipewire_with_an_alsa_target,
        &[clear_targets, set_targets_and_alsa_hdmi],
    );
    compete(pipewire_preference, &[set_targets_and_alsa_hdmi]);
    compete(pipewire_with_an_alsa_target, &[replace_targets]);
}

/// A cancelled launch never reaches PLAYING: its teardown holds the cards from the
/// cancel until it released, whatever the lease's own launch timer says meanwhile.
#[test]
fn a_cancelled_launch_opens_no_card_before_it_released() {
    for cancelled in 5..=23 {
        for setup in [preference, targets] {
            let calls = [
                (5, Call::Start),
                (cancelled, Call::Stop),
                (cancelled + 20, Call::Released),
            ];
            for (name, row) in rows() {
                let mut rig = setup();
                for step in 0..=cancelled + 20 + RECOVERY {
                    for (_, call) in calls.iter().filter(|(due, _)| *due == step) {
                        rig.call(*call, &row);
                    }
                    rig.tick();
                    rig.check(&(name, cancelled, step));
                }
                assert!(rig.holds_a_card(), "{name} cancelled at {cancelled}");
            }
        }
    }
}

#[test]
fn a_cancelled_launch_opens_no_card_when_its_targets_are_cleared() {
    let calls = [(5, Call::Start), (12, Call::Stop), (40, Call::Released)];
    compete_from(0, targets, &calls, &[clear_targets]);
    compete_from(0, preference, &calls, &[unplug, plug]);
}

#[test]
fn a_restart_after_stop_opens_no_card_in_either_session() {
    for gap in 0..4 {
        let calls = [
            (3, Call::Start),
            (5, Call::Playing),
            (7, Call::Stop),
            (9, Call::Released),
            (9 + gap, Call::Start),
            (11 + gap, Call::Playing),
            (13 + gap, Call::Stop),
            (15 + gap, Call::Released),
        ];
        compete_from(0, targets, &calls, &[clear_targets]);
        compete_from(0, preference, &calls, &[set_targets]);
        compete_from(0, preference, &calls, &[unplug, plug]);
    }
}

#[test]
fn a_failed_launch_returns_every_card_at_once() {
    for (name, row) in rows() {
        for setup in [preference, targets] {
            let mut rig = setup();
            rig.run(5);
            rig.call(Call::Start, &row);
            for step in 0..18 {
                rig.tick();
                rig.check(&(name, step));
            }
            rig.in_flight = None;
            rig.meter.confirm_stream(false, rig.now());
            rig.run(1);
            assert!(rig.holds_a_card(), "{name}");
        }
    }
}

#[test]
fn a_session_longer_than_the_backstops_opens_no_card() {
    for (name, row) in rows() {
        for (setup, event) in [
            (targets as fn() -> Rig, clear_targets as fn(&mut Rig)),
            (no_sidecar as fn() -> Rig, plug as fn(&mut Rig)),
        ] {
            let mut rig = setup();
            rig.run(5);
            rig.call(Call::Start, &row);
            rig.call(Call::Playing, &row);
            event(&mut rig);
            let playing = rig.now();
            while rig.now() < playing + BACKSTOP * 2 {
                rig.tick();
                rig.check(&(name, rig.ticks));
            }
        }
    }
}

#[test]
fn an_abandoned_launch_or_teardown_returns_every_card_at_its_backstop() {
    for (name, row) in rows() {
        for setup in [preference, targets] {
            for calls in [
                &[Call::Start][..],
                &[Call::Start, Call::Playing, Call::Stop][..],
            ] {
                let mut rig = setup();
                rig.run(5);
                for call in calls {
                    rig.call(*call, &row);
                }
                let abandoned = rig.now();
                while rig.now() < abandoned + BACKSTOP {
                    rig.tick();
                    rig.check(&(name, rig.ticks));
                }
                rig.in_flight = None;
                rig.run(2);
                assert!(rig.holds_a_card(), "{name}: the meter recovers");
            }
        }
    }
}

/// A launch that outlived its backstop found the meter holding cards again. Playing, it
/// takes every one back, and its own levels still reach the operator.
#[test]
fn a_launch_that_outlives_its_backstop_takes_every_card_back() {
    for (name, row) in rows() {
        for setup in [preference, targets] {
            for late in 2..6 {
                let mut rig = setup();
                rig.run(5);
                rig.call(Call::Start, &row);
                rig.in_flight = None;
                let launched = rig.now();
                while rig.now() < launched + BACKSTOP {
                    rig.tick();
                }
                rig.run(late);
                assert!(rig.holds_a_card(), "{name}: the backstop lapsed");

                rig.call(Call::Playing, &row);
                rig.take_off();
                for step in 0..60 {
                    rig.check(&(name, late, step));
                    rig.tick();
                }
                let level = AudioLevel::new(0, vec![-24.0], vec![-11.0]);
                let events = rig.meter.note_streaming_level(level, rig.now());
                assert!(is_program_level(events.last()), "{name}: {events:?}");
                rig.call(Call::Stop, &row);
                for step in 0..12 {
                    rig.tick();
                    rig.check(&(name, late, step));
                }
                rig.call(Call::Released, &row);
                rig.run(RECOVERY);
                assert!(rig.holds_a_card(), "{name}: the meter recovers");
            }
        }
    }
}

/// The same late launch cancelled instead: its teardown still holds the cards, so a card
/// that returns meanwhile reopens nothing, not even a host that had parked.
#[test]
fn a_late_cancelled_launch_reopens_no_returning_card() {
    for (name, row) in rows() {
        for setup in [preference, targets] {
            for at in 0..12 {
                let mut rig = setup();
                rig.run(5);
                rig.call(Call::Start, &row);
                rig.in_flight = None;
                let launched = rig.now();
                while rig.now() < launched + BACKSTOP {
                    rig.tick();
                }
                rig.run(2);
                unplug(&mut rig);
                rig.run(2);
                assert!(!rig.holds_a_card(), "{name}: the unplugged card is closed");

                rig.call(Call::Stop, &row);
                rig.take_off();
                for step in 0..12 {
                    if step == at {
                        plug(&mut rig);
                    }
                    rig.tick();
                    rig.check(&(name, at, step));
                }
                rig.call(Call::Released, &row);
                rig.run(RECOVERY);
                assert!(rig.holds_a_card(), "{name}: the meter recovers");
            }
        }
    }
}

/// A quarantined sidecar is only ever polled or closed; its release completing under a
/// program unblocks its target without opening it.
#[test]
fn a_quarantined_release_that_completes_under_a_program_opens_no_card() {
    for at in 0..20 {
        let mut clock = Clock::new();
        let devices = registry(&[("a-usb", "usbaudio")], clock.t0);
        let factory = SlowReleaseFactory::default();
        let held = Rc::clone(&factory.held);
        let opens = Rc::clone(&factory.opens);
        let mut meter = AudioMeter::with_factory(AudioBackend::Pipewire, factory);
        clock.run(&mut meter, &devices, 2);
        meter
            .begin_stream(&MeterMode::Device(USB.to_string()), clock.now())
            .expect("a PipeWire program shares the card");
        meter.reconfigure_backend(AudioBackend::Alsa);
        assert!(held.get(), "the release is outstanding in quarantine");
        for step in 0..20 {
            match step {
                5 => drop(meter.confirm_stream(true, clock.now())),
                12 => drop(meter.stream_stopping(clock.now())),
                _ => {}
            }
            if step == at {
                held.set(false);
            }
            clock.run(&mut meter, &devices, 1);
            assert_eq!(opens.get(), 1, "released at {at}, step {step}");
        }
        meter.stream_released(clock.now());
        clock.run(&mut meter, &devices, 2);
        assert_eq!(opens.get(), 2, "the meter recovers after release");
    }
}

/// A start may need any card, so a sidecar that acknowledged a release it did not
/// perform refuses it, whichever card it is on.
#[test]
fn a_preference_still_holding_any_card_refuses_the_start() {
    for row in rows()
        .into_iter()
        .map(|(_, row)| row)
        .chain([MeterMode::Device(MINI.to_string())])
    {
        let mut clock = Clock::new();
        let devices = registry(&[("a-usb", "usbaudio")], clock.t0);
        let mut meter = AudioMeter::with_factory(AudioBackend::Alsa, FalseAckFactory);
        clock.run(&mut meter, &devices, 2);
        assert_eq!(
            meter.begin_stream(&row, clock.now()).err(),
            Some(StartFailure::DeviceBusy.as_str())
        );
    }
}

/// A refused start took nothing: the idle meter carries on before the engine even
/// reports the failure, whichever release it was refused for.
#[test]
fn a_refused_start_bars_nothing() {
    fn refuse<F: SidecarFactory>(factory: F, held_by: &[WireTarget]) {
        let mut clock = Clock::new();
        let devices = registry(&[("a-usb", "usbaudio")], clock.t0);
        let mut meter = AudioMeter::with_factory(AudioBackend::Alsa, factory);
        meter.set_targets(held_by);
        clock.run(&mut meter, &devices, 3);
        assert_eq!(
            meter
                .begin_stream(&MeterMode::ProgramAudio, clock.now())
                .err(),
            Some(StartFailure::DeviceBusy.as_str())
        );

        meter.set_targets(&[target("net", "embedded")]);
        let events = clock.run(&mut meter, &devices, 1);

        expect_states(&events, &[("net", MeterInputState::Unsupported)]);
    }
    refuse(UnreleasableFactory::default(), &[target("a", USB)]);
    refuse(UnreleasableFactory::default(), &[]);
    refuse(FalseAckFactory, &[]);
}

#[test]
fn clearing_the_targets_keeps_the_sessions_program_levels() {
    let mut rig = targets();
    let row = MeterMode::Device(USB.to_string());
    rig.run(5);
    rig.call(Call::Start, &row);
    rig.call(Call::Playing, &row);
    rig.run(2);
    clear_targets(&mut rig);
    rig.run(2);

    let level = AudioLevel::new(0, vec![-24.0], vec![-11.0]);
    let events = rig.meter.note_streaming_level(level, rig.now());

    assert!(is_program_level(events.last()), "{events:?}");
    assert!(
        is_program_level(rig.meter.snapshot().as_ref()),
        "a new subscriber gets it too"
    );
}

/// A launch without audio takes no lease, and a backend change mid-launch does not make
/// the meter forget that: its idle states keep being published.
#[test]
fn a_backend_change_never_makes_a_silent_launch_take_the_lease() {
    let mut rig = targets();
    rig.run(5);
    rig.meter
        .begin_stream(&MeterMode::ModeNone, rig.now())
        .expect("no lease to take");
    to_pipewire(&mut rig);
    rig.meter.confirm_stream(true, rig.now());

    let published: Vec<Event> = (0..5).flat_map(|_| rig.tick()).collect();

    assert!(
        published.iter().any(|event| !states(event).is_empty()),
        "a session without audio keeps publishing idle states"
    );
}

fn is_program_level(event: Option<&Event>) -> bool {
    matches!(
        event,
        Some(Event::AudioLevel {
            source: Some(source),
            ..
        }) if source.owner == WireOwner::Streaming
    )
}

/// Acknowledges every release without performing it.
struct FalseAck;

impl MeterSidecar for FalseAck {
    fn open(&mut self) -> bool {
        true
    }

    fn close(&mut self) -> bool {
        true
    }

    fn poll_level(&mut self) -> Option<AudioLevel> {
        None
    }

    fn is_open(&self) -> bool {
        true
    }
}

struct FalseAckFactory;

impl SidecarFactory for FalseAckFactory {
    type Sidecar = FalseAck;

    fn open(
        &mut self,
        _backend: AudioBackend,
        _device: &str,
    ) -> Result<FalseAck, Option<FalseAck>> {
        Ok(FalseAck)
    }
}
