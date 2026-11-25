//! Drive the real registry and coordinator; only capture I/O and its release reply are fake.

use std::sync::mpsc::{channel, Receiver, Sender};

use super::*;

mod lifecycle;
mod program_reporting;

const CARD: &str = "hw:CARD=DJIPocket3";
const OLD: &str = "71";
const NEW: &str = "alsa_input.usb-DJI_MIC_MINI.analog-stereo";
const PW: AudioBackend = AudioBackend::Pipewire;

fn node(id: &str, card: &str, name: Option<&str>, serial: &str) -> DiscoveredDevice {
    DiscoveredDevice::audio("DJI MIC MINI", id)
        .with_alsa_card_id(card)
        .with_pipewire_node(PipeWireNodeIdentity {
            node_name: name.map(str::to_owned),
            object_serial: Some(serial.to_owned()),
            alsa_card_id: Some(card.to_owned()),
            ..PipeWireNodeIdentity::default()
        })
}

struct CaptureIo {
    open: bool,
    device_error: Rc<Cell<bool>>,
    release: Option<(Receiver<bool>, Rc<Cell<bool>>)>,
}

impl MeterSidecar for CaptureIo {
    fn open(&mut self) -> bool {
        self.open = true;
        true
    }

    fn close(&mut self) -> bool {
        if !self.open {
            return true;
        }
        if let Some((reply, held)) = &self.release {
            if !matches!(reply.try_recv(), Ok(true)) {
                return false;
            }
            held.set(false);
        }
        self.open = false;
        true
    }

    fn poll_level(&mut self) -> Option<AudioLevel> {
        self.open
            .then(|| AudioLevel::new(0, vec![-20.0], vec![-10.0]))
    }

    fn is_open(&self) -> bool {
        self.open
    }

    fn take_device_error(&mut self) -> bool {
        self.device_error.replace(false)
    }
}

struct Factory {
    routes: Vec<(AudioBackend, String)>,
    device_error: Rc<Cell<bool>>,
    first_release: Option<(Receiver<bool>, Rc<Cell<bool>>)>,
    fail_first_open: bool,
    fail_next_open: bool,
}

impl SidecarFactory for Factory {
    type Sidecar = CaptureIo;

    fn open(
        &mut self,
        backend: AudioBackend,
        address: &str,
    ) -> Result<CaptureIo, Option<CaptureIo>> {
        self.routes.push((backend, address.to_owned()));
        if std::mem::take(&mut self.fail_next_open) {
            return Err(None);
        }
        let release = self.first_release.take();
        if let Some((_, held)) = &release {
            held.set(true);
        }
        let sidecar = CaptureIo {
            open: true,
            device_error: Rc::clone(&self.device_error),
            release,
        };
        if self.fail_first_open && self.routes.len() == 1 {
            Err(Some(sidecar))
        } else {
            Ok(sidecar)
        }
    }
}

struct Rig {
    clock: Clock,
    devices: DeviceRegistry,
    meter: AudioMeter<Factory>,
    first_held: Rc<Cell<bool>>,
}

impl Rig {
    fn new() -> (Self, Sender<bool>) {
        let (ack, receiver) = channel();
        let first_held = Rc::new(Cell::new(false));
        let factory = Factory {
            routes: Vec::new(),
            device_error: Rc::new(Cell::new(false)),
            first_release: Some((receiver, Rc::clone(&first_held))),
            fail_first_open: false,
            fail_next_open: false,
        };
        let mut rig = Self {
            clock: Clock::new(),
            devices: DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink)),
            meter: AudioMeter::with_factory(PW, factory),
            first_held,
        };
        rig.observe(node("audio0", "DJIPocket3", None, OLD));
        (rig, ack)
    }

    fn observe(&mut self, device: DiscoveredDevice) {
        self.devices.observe_added(device, self.clock.now());
        self.devices.flush(self.clock.now());
    }

    fn refresh_dji(&mut self, name: &str) {
        self.observe(node("audio0", "DJIPocket3", Some(name), "72"));
    }

    fn tick(&mut self, steps: u32) -> Vec<Event> {
        self.clock.run(&mut self.meter, &self.devices, steps)
    }

    fn assert_routes(&self, expected: &[(AudioBackend, &str)]) {
        let routes: Vec<_> = self
            .meter
            .factory
            .routes
            .iter()
            .map(|(backend, address)| (*backend, address.as_str()))
            .collect();
        assert_eq!(routes, expected);
    }
}

#[test]
fn a_pipewire_address_change_waits_for_verified_release_of_the_same_card() {
    let (mut rig, ack) = Rig::new();
    let mic = target("mic", CARD);
    let alias = target("alias", "plughw:CARD=DJIPocket3,DEV=0");
    rig.meter.set_targets(&[mic.clone(), alias.clone()]);
    expect_states(
        &rig.tick(2),
        &[
            ("mic", MeterInputState::Level),
            ("alias", MeterInputState::Level),
        ],
    );
    rig.assert_routes(&[(PW, OLD)]);

    rig.refresh_dji(NEW);
    rig.observe(node("audio1", "usbaudio", Some(USB), "73"));
    rig.meter.set_targets(&[mic, alias, target("usb", USB)]);
    let pending = rig.tick(3);
    assert!(rig.first_held.get(), "the original capture is still held");
    rig.assert_routes(&[(PW, OLD), (PW, USB)]);
    expect_states(
        &pending,
        &[
            ("mic", MeterInputState::Busy),
            ("alias", MeterInputState::Busy),
            ("usb", MeterInputState::Level),
        ],
    );
    assert_eq!(inputs(last_targets_event(&pending)), ["usb"]);

    ack.send(true).expect("old release still has an owner");
    let recovered = rig.tick(4);
    assert!(!rig.first_held.get(), "old release was confirmed");
    rig.assert_routes(&[(PW, OLD), (PW, USB), (PW, NEW)]);
    assert_eq!(
        inputs(last_targets_event(&recovered)),
        ["mic", "alias", "usb"]
    );
}

#[test]
fn unconfirmed_release_survives_unplug_target_removal_and_successive_addresses() {
    for reply in [Some(false), None] {
        let (mut rig, ack) = Rig::new();
        rig.meter.set_targets(&[target("mic", CARD)]);
        rig.tick(2);

        rig.devices.observe_removed("audio0", rig.clock.now());
        rig.devices.flush(rig.clock.now());
        expect_states(&rig.tick(1), &[("mic", MeterInputState::Absent)]);
        if let Some(reply) = reply {
            ack.send(reply).expect("old release still has an owner");
        }
        drop(ack);

        rig.meter.set_targets(&[]);
        rig.tick(1);
        rig.meter.set_targets(&[target("again", CARD)]);
        for address in [OLD, NEW, "alsa_input.usb-DJI_MIC_MINI.reconnected"] {
            rig.refresh_dji(address);
            let polled = rig.tick(2);
            rig.assert_routes(&[(PW, OLD)]);
            let snapshot = rig.meter.snapshot().expect("current target state");
            assert_eq!(
                states(&snapshot),
                [("again".to_owned(), MeterInputState::Busy)]
            );
            assert!(polled.iter().all(|event| inputs(event).is_empty()));
        }
        assert!(rig.first_held.get(), "no positive release arrived");
    }
}

#[test]
fn an_outstanding_release_fences_reused_native_address_but_not_another_backend() {
    let (mut rig, ack) = Rig::new();
    rig.meter.set_targets(&[target("mic", CARD)]);
    rig.tick(2);

    rig.refresh_dji(NEW);
    rig.observe(node("audio1", "usbaudio", None, OLD));
    rig.meter
        .set_targets(&[target("usb", USB), alsa_target("direct", CARD)]);
    let pending = rig.tick(2);
    rig.assert_routes(&[(PW, OLD), (AudioBackend::Alsa, CARD)]);
    expect_states(
        &pending,
        &[
            ("usb", MeterInputState::Busy),
            ("direct", MeterInputState::Level),
        ],
    );

    ack.send(true).expect("old release still has an owner");
    rig.tick(2);
    rig.assert_routes(&[(PW, OLD), (AudioBackend::Alsa, CARD), (PW, OLD)]);
}

#[test]
fn a_failed_realization_keeps_its_card_fenced_across_address_changes() {
    let (mut rig, ack) = Rig::new();
    rig.meter.factory.fail_first_open = true;
    rig.meter.set_targets(&[target("mic", CARD)]);
    expect_states(&rig.tick(1), &[("mic", MeterInputState::Busy)]);
    assert!(rig.first_held.get(), "the failed realization is still held");

    rig.refresh_dji(NEW);
    rig.clock.ticks += 20; // Beyond the failed-open retry deadline.
    rig.tick(1);
    rig.assert_routes(&[(PW, OLD)]);

    ack.send(true).expect("failed realization is retained");
    let recovered = rig.tick(2);
    rig.assert_routes(&[(PW, OLD), (PW, NEW)]);
    assert_eq!(inputs(last_targets_event(&recovered)), ["mic"]);
}

#[test]
fn targets_wait_for_the_retained_preference_sidecar_but_not_the_pipewire_program() {
    for park_during_program in [false, true] {
        let (mut rig, ack) = Rig::new();
        rig.tick(2);
        rig.meter
            .begin_stream(&MeterMode::Device(CARD.to_owned()), PW, rig.clock.now())
            .expect("PipeWire shares with the program");
        rig.meter.confirm_stream(true, rig.clock.now());
        assert!(rig.first_held.get(), "preference shares with the program");

        rig.refresh_dji(NEW);
        rig.observe(node("audio1", "usbaudio", Some(USB), "73"));
        rig.meter
            .set_targets(&[target("mic", CARD), target("usb", USB)]);
        rig.tick(2);
        rig.assert_routes(&[(PW, OLD), (PW, USB)]);

        if park_during_program {
            rig.meter.factory.device_error.set(true);
        } else {
            rig.meter.stream_released(rig.clock.now());
            rig.tick(1);
            rig.assert_routes(&[(PW, OLD), (PW, USB)]);
        }
        ack.send(true).expect("old release still has an owner");
        rig.tick(2);
        assert!(!rig.first_held.get());
        rig.assert_routes(&[(PW, OLD), (PW, USB), (PW, NEW)]);
    }
}
