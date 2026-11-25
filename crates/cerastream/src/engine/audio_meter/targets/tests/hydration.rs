//! What a new `audio-level` subscriber is hydrated with after the targets change.
use super::*;

/// What the server would hydrate a NEW `audio-level` subscriber with.
fn hydrated_inputs(meter: &AudioMeter<FakeFactory>) -> Vec<String> {
    meter.snapshot().as_ref().map(inputs).unwrap_or_default()
}

#[test]
fn a_new_subscriber_never_gets_the_old_devices_level_after_a_rebind() {
    let mut clock = Clock::new();
    let devices = registry(&[("a-usb", "usbaudio"), ("b-mini", "MINI")], clock.t0);
    let factory = FakeFactory::default()
        .with(USB, Card::Producing)
        .with(MINI, Card::NeverTriggers);
    let mut meter = AudioMeter::with_factory(AudioBackend::Alsa, factory);
    meter.set_targets(&[target("x", USB)]);
    clock.run(&mut meter, &devices, 3);
    assert_eq!(hydrated_inputs(&meter), ["x"], "device A's level is cached");

    meter.set_targets(&[target("x", MINI)]);

    assert!(
        hydrated_inputs(&meter).is_empty(),
        "device A's cached level must not be served under the reused id"
    );
    clock.run(&mut meter, &devices, 5);
    assert!(
        hydrated_inputs(&meter).is_empty(),
        "device B has delivered nothing"
    );
}

#[test]
fn a_new_subscriber_never_gets_a_removed_or_reopened_targets_level() {
    let mut clock = Clock::new();
    let devices = registry(&[("a-usb", "usbaudio"), ("b-mini", "MINI")], clock.t0);
    let cards = || {
        FakeFactory::default()
            .with(USB, Card::Producing)
            .with(MINI, Card::Producing)
    };

    let mut removed = AudioMeter::with_factory(AudioBackend::Alsa, cards());
    removed.set_targets(&[target("x", USB), target("y", MINI)]);
    clock.run(&mut removed, &devices, 3);
    removed.set_targets(&[target("y", MINI)]);
    assert!(!hydrated_inputs(&removed).contains(&"x".to_string()));

    let mut rerouted = AudioMeter::with_factory(AudioBackend::Pipewire, cards());
    rerouted.set_targets(&[target("x", USB)]);
    clock.run(&mut rerouted, &devices, 3);
    rerouted.reconfigure_backend(AudioBackend::Alsa);
    assert!(
        hydrated_inputs(&rerouted).is_empty(),
        "another backend is another capture"
    );
}

#[test]
fn the_single_preference_level_is_not_hydrated_once_targets_are_acknowledged() {
    let mut clock = Clock::new();
    let devices = registry(&[("a-usb", "usbaudio"), ("b-mini", "MINI")], clock.t0);
    let factory = FakeFactory::default()
        .with(USB, Card::Producing)
        .with(MINI, Card::Producing);
    let mut meter = AudioMeter::with_factory(AudioBackend::Alsa, factory);
    clock.run(&mut meter, &devices, 3);
    assert!(
        matches!(
            meter.snapshot(),
            Some(Event::AudioLevel {
                rms_db: Some(_),
                ..
            })
        ),
        "the single preference meters the first card"
    );

    meter.set_targets(&[target("x", MINI)]);

    assert!(
        !matches!(
            meter.snapshot(),
            Some(Event::AudioLevel {
                rms_db: Some(_),
                ..
            })
        ),
        "the first target's top level must not be another card's"
    );
}

#[test]
fn hostless_program_level_is_not_hydrated_after_release() {
    let now = Instant::now();
    let mut meter = AudioMeter::with_factory(AudioBackend::Alsa, FakeFactory::default());
    meter.set_targets(&[target("mic", USB)]);
    meter
        .begin_stream(&MeterMode::ProgramAudio, AudioBackend::Alsa, now)
        .unwrap();
    meter.confirm_stream(true, now);
    let events = meter.note_streaming_level(AudioLevel::new(0, vec![-24.0], vec![-11.0]), now);
    assert!(matches!(
        events.as_slice(),
        [Event::AudioLevel {
            source: Some(source),
            rms_db: Some(_),
            ..
        }] if source.owner == WireOwner::Streaming
    ));
    assert_eq!(meter.snapshot().as_ref(), events.first());

    meter.stream_stopping(now);
    meter.stream_released(now);

    assert!(
        meter.snapshot().is_none(),
        "released hostless program level must not hydrate a subscriber"
    );
}
