//! A start waits for, or refuses, every capture that may still hold its card, and only
//! target captures are pinned to their device.
use super::*;

/// A real sidecar's release: never complete at a zero-wait poll, complete within the
/// bounded close.
pub(super) struct SlowRelease {
    held: Rc<Cell<bool>>,
}

impl MeterSidecar for SlowRelease {
    fn open(&mut self) -> bool {
        self.held.set(true);
        true
    }

    fn close(&mut self) -> bool {
        self.held.set(false);
        true
    }

    fn poll_release(&mut self) -> bool {
        !self.held.get()
    }

    fn poll_level(&mut self) -> Option<AudioLevel> {
        None
    }

    fn is_open(&self) -> bool {
        self.held.get()
    }
}

#[derive(Default)]
pub(super) struct SlowReleaseFactory {
    pub(super) held: Rc<Cell<bool>>,
    pub(super) opens: Rc<Cell<usize>>,
}

impl SidecarFactory for SlowReleaseFactory {
    type Sidecar = SlowRelease;

    fn open(
        &mut self,
        _backend: AudioBackend,
        _device: &str,
    ) -> Result<SlowRelease, Option<SlowRelease>> {
        self.held.set(true);
        self.opens.set(self.opens.get() + 1);
        Ok(SlowRelease {
            held: Rc::clone(&self.held),
        })
    }
}

#[test]
fn start_is_refused_while_a_just_removed_target_still_holds_its_device() {
    let mut clock = Clock::new();
    let devices = registry(&[("a-usb", "usbaudio")], clock.t0);
    let factory = UnreleasableFactory::default();
    let live = Rc::clone(&factory.live);
    let mut meter = AudioMeter::with_factory(AudioBackend::Alsa, factory);
    meter.set_targets(&[target("a", USB)]);
    clock.run(&mut meter, &devices, 3);

    meter.set_targets(&[]);
    let refusal = meter.begin_stream(
        &MeterMode::Device(USB.to_string()),
        AudioBackend::Alsa,
        clock.now(),
    );

    assert_eq!(refusal.err(), Some(StartFailure::DeviceBusy.as_str()));
    assert_eq!(
        live.get(),
        1,
        "retained, never dropped with its release open"
    );
}

#[test]
fn start_is_refused_while_a_quarantined_target_still_holds_its_device() {
    let mut clock = Clock::new();
    let devices = registry(&[("a-usb", "usbaudio")], clock.t0);
    let factory = UnreleasableFactory::default();
    let live = Rc::clone(&factory.live);
    let mut meter = AudioMeter::with_factory(AudioBackend::Alsa, factory);
    meter.set_targets(&[target("a", USB)]);
    clock.run(&mut meter, &devices, 3);
    meter.set_targets(&[target("net", "embedded")]);
    clock.run(&mut meter, &devices, 1);

    for attempt in 0..2 {
        let refusal = meter.begin_stream(
            &MeterMode::Device(USB.to_string()),
            AudioBackend::Alsa,
            clock.now(),
        );
        assert_eq!(
            refusal.err(),
            Some(StartFailure::DeviceBusy.as_str()),
            "attempt {attempt}: never open on a PCM still held in quarantine"
        );
        meter.confirm_stream(false, clock.now());
        clock.run(&mut meter, &devices, 1);
    }
    assert_eq!(live.get(), 1);
}

#[test]
fn start_waits_for_a_quarantined_release_that_completes_within_its_bound() {
    let mut clock = Clock::new();
    let devices = registry(&[("a-usb", "usbaudio")], clock.t0);
    let factory = SlowReleaseFactory::default();
    let held = Rc::clone(&factory.held);
    let mut meter = AudioMeter::with_factory(AudioBackend::Alsa, factory);
    clock.run(&mut meter, &devices, 2);
    assert!(held.get(), "the single-preference ALSA sidecar is open");
    meter.reconfigure_backend(AudioBackend::Pipewire);
    assert!(held.get(), "its release is still outstanding in quarantine");

    meter
        .begin_stream(
            &MeterMode::Device(USB.to_string()),
            AudioBackend::Pipewire,
            clock.now(),
        )
        .expect("a release that completes within the bound does not refuse the start");

    assert!(!held.get(), "released before the program may open the card");
}

#[test]
fn a_quarantined_shared_capture_never_refuses_a_pipewire_program() {
    let mut clock = Clock::new();
    let devices = registry(&[("a-usb", "usbaudio")], clock.t0);
    let factory = UnreleasableFactory::default();
    let live = Rc::clone(&factory.live);
    let mut meter = AudioMeter::with_factory(AudioBackend::Pipewire, factory);
    meter.set_targets(&[target("a", USB)]);
    clock.run(&mut meter, &devices, 3);
    meter.set_targets(&[target("net", "embedded")]);
    clock.run(&mut meter, &devices, 1);
    assert_eq!(live.get(), 1, "outstanding in quarantine");

    assert!(meter
        .begin_stream(
            &MeterMode::Device(USB.to_string()),
            AudioBackend::Pipewire,
            clock.now()
        )
        .is_ok());
}

#[test]
fn only_target_captures_open_streams_pinned_to_their_device() {
    let mut clock = Clock::new();
    let devices = registry(&[("a-usb", "usbaudio")], clock.t0);
    let factory = FakeFactory::default().with(USB, Card::Producing);
    let pinned = Rc::clone(&factory.pinned);
    let opened = Rc::clone(&factory.opened);
    let mut meter = AudioMeter::with_factory(AudioBackend::Pipewire, factory);
    clock.run(&mut meter, &devices, 2);
    assert_eq!(opened.borrow().len(), 1);
    assert!(
        pinned.borrow().is_empty(),
        "the single preference is not pinned"
    );

    meter.set_targets(&[target("mic", USB)]);
    clock.run(&mut meter, &devices, 2);

    assert_eq!(*pinned.borrow(), [USB]);
}
