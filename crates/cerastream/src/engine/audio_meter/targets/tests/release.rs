//! A Start against a REAL sidecar pipeline whose release ended without a positive
//! acknowledgement: the worker reported `false`, or was lost. Neither is a release.
use std::sync::mpsc::{channel, Receiver};

use cerastream_core::graph::ElementSpec;
use cerastream_core::preview::{build_meter_sidecar_spec, MeterSidecarPipeline};
use gstreamer as gst;
use gstreamer::prelude::*;

use super::*;

type Release = fn(&gst::Pipeline) -> Receiver<bool>;

fn reports_failure(_: &gst::Pipeline) -> Receiver<bool> {
    let (tx, rx) = channel();
    tx.send(false).expect("the receiver is alive");
    rx
}

fn vanishes(_: &gst::Pipeline) -> Receiver<bool> {
    channel().1
}

/// Returns the pipeline to NULL whatever the test's outcome.
#[derive(Clone, Default)]
struct Tone(Rc<RefCell<Option<gst::Pipeline>>>);

impl Tone {
    fn stop(&self) {
        if let Some(pipeline) = self.0.borrow().as_ref() {
            pipeline.set_state(gst::State::Null).expect("NULL");
        }
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) == 1 {
            self.stop();
        }
    }
}

struct ScriptedFactory {
    release: Release,
    tone: Tone,
}

impl SidecarFactory for ScriptedFactory {
    type Sidecar = MeterSidecarPipeline;

    fn open(
        &mut self,
        _backend: AudioBackend,
        device: &str,
    ) -> Result<MeterSidecarPipeline, Option<MeterSidecarPipeline>> {
        let mut spec = build_meter_sidecar_spec(device);
        spec.elements[0] = ElementSpec::new("audiotestsrc").prop("is-live", "true");
        let mut sidecar =
            MeterSidecarPipeline::realize_with_release_for_test(&spec, device, self.release)
                .map_err(|_| None)?;
        self.tone.0.borrow_mut().replace(sidecar.pipeline().clone());
        if sidecar.open() {
            Ok(sidecar)
        } else {
            Err(Some(sidecar))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Holder {
    LiveTarget,
    JustRemovedTarget,
    QuarantinedTarget,
    Preference,
}

fn start_is_refused_until_null_is_verified(release: Release, holder: Holder) {
    gst::init().expect("GStreamer");
    let mut clock = Clock::new();
    let devices = registry(&[("a-usb", "usbaudio")], clock.t0);
    let tone = Tone::default();
    let mut meter = AudioMeter::with_factory(
        AudioBackend::Alsa,
        ScriptedFactory {
            release,
            tone: tone.clone(),
        },
    );
    if holder != Holder::Preference {
        meter.set_targets(&[target("mic", USB)]);
    }
    clock.run(&mut meter, &devices, 3);
    let pipeline = tone.0.borrow().clone().expect("a sidecar was opened");
    assert_eq!(pipeline.current_state(), gst::State::Playing);
    if matches!(
        holder,
        Holder::JustRemovedTarget | Holder::QuarantinedTarget
    ) {
        meter.set_targets(&[target("net", "embedded")]);
    }
    if holder == Holder::QuarantinedTarget {
        clock.run(&mut meter, &devices, 2);
    }

    for attempt in 0..3 {
        let refusal = meter.begin_stream(
            &MeterMode::Device(USB.to_string()),
            AudioBackend::Alsa,
            clock.now(),
        );
        assert_eq!(
            refusal.err(),
            Some(StartFailure::DeviceBusy.as_str()),
            "start {attempt} while the pipeline is {:?}",
            pipeline.current_state()
        );
        meter.confirm_stream(false, clock.now());
        meter.poll_quarantine();
    }

    tone.stop();
    assert!(
        meter
            .begin_stream(
                &MeterMode::Device(USB.to_string()),
                AudioBackend::Alsa,
                clock.now()
            )
            .is_ok(),
        "a release verified at NULL no longer refuses"
    );
}

macro_rules! unconfirmed_release {
    ($($name:ident: $release:ident, $holder:ident;)*) => {$(
        #[test]
        fn $name() {
            start_is_refused_until_null_is_verified($release, Holder::$holder);
        }
    )*};
}

unconfirmed_release! {
    a_failed_release_of_a_live_target_refuses_start: reports_failure, LiveTarget;
    a_failed_release_of_a_just_removed_target_refuses_start: reports_failure, JustRemovedTarget;
    a_failed_release_of_a_quarantined_target_refuses_start: reports_failure, QuarantinedTarget;
    a_failed_release_of_the_preference_refuses_start: reports_failure, Preference;
    a_lost_release_of_a_live_target_refuses_start: vanishes, LiveTarget;
    a_lost_release_of_a_just_removed_target_refuses_start: vanishes, JustRemovedTarget;
    a_lost_release_of_a_quarantined_target_refuses_start: vanishes, QuarantinedTarget;
    a_lost_release_of_the_preference_refuses_start: vanishes, Preference;
}

/// A single-preference sidecar that neither releases nor reopens: the host parks, and
/// a parked host takes no release step of its own on the next start (ADR-0007 section 4).
struct ParkedUnreleased {
    open: bool,
}

impl MeterSidecar for ParkedUnreleased {
    fn open(&mut self) -> bool {
        false
    }

    fn close(&mut self) -> bool {
        self.open = false;
        false
    }

    fn poll_level(&mut self) -> Option<AudioLevel> {
        None
    }

    fn is_open(&self) -> bool {
        self.open
    }

    fn may_hold_device(&self) -> bool {
        true
    }
}

struct ParkedUnreleasedFactory;

impl SidecarFactory for ParkedUnreleasedFactory {
    type Sidecar = ParkedUnreleased;

    fn open(
        &mut self,
        _backend: AudioBackend,
        _device: &str,
    ) -> Result<ParkedUnreleased, Option<ParkedUnreleased>> {
        Ok(ParkedUnreleased { open: true })
    }
}

#[test]
fn a_parked_preference_that_never_released_refuses_the_next_start_too() {
    // MINI is not the sidecar's card, so no card-specific check can be what refuses it.
    for device in [USB, MINI] {
        let mut clock = Clock::new();
        let devices = registry(&[("a-usb", "usbaudio")], clock.t0);
        let mut meter = AudioMeter::with_factory(AudioBackend::Alsa, ParkedUnreleasedFactory);
        clock.run(&mut meter, &devices, 2);

        for attempt in 0..3 {
            assert_eq!(
                meter
                    .begin_stream(
                        &MeterMode::Device(device.to_string()),
                        AudioBackend::Alsa,
                        clock.now()
                    )
                    .err(),
                Some(StartFailure::DeviceBusy.as_str()),
                "{device}: start {attempt}"
            );
            meter.confirm_stream(false, clock.now());
        }
    }
}

#[tokio::test]
async fn non_mix_meter_bridge_keeps_program_hydration_when_the_idle_sidecar_errors() {
    use crate::engine::{Config, Engine, HardwareKind, PROGRAM_LEVEL_ELEMENT};
    use cerastream_ipc::{engine::EngineControl, EventBus};
    use tokio::sync::broadcast::error::TryRecvError;

    use super::super::super::{AudioMeterHost, CaptureRoute, Live, MeterTarget};

    gst::init().expect("GStreamer");
    let mut factory = ScriptedFactory {
        tone: Tone::default(),
        release: |pipeline| {
            pipeline.set_state(gst::State::Null).expect("NULL");
            let (tx, rx) = channel();
            tx.send(true).expect("release receiver");
            rx
        },
    };
    let backend = AudioBackend::Pipewire;
    let sidecar = factory
        .open(backend, USB)
        .unwrap_or_else(|_| panic!("synthetic sidecar must open"));
    let sidecar_bus = sidecar.pipeline().bus().expect("sidecar bus");
    let timeout = gst::ClockTime::from_seconds(2);
    let tone_level = sidecar_bus
        .timed_pop_filtered(timeout, &[gst::MessageType::Element])
        .expect("synthetic tone level");
    let reading = tone_level.structure().expect("level payload");
    let level = AudioLevel::from_structure(reading).expect("valid tone reading");
    let tap = gst::ElementFactory::make("level")
        .name(PROGRAM_LEVEL_ELEMENT)
        .build()
        .expect("program level tap");
    let message = gst::message::Element::builder(reading.to_owned())
        .src(&tap)
        .build();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let bus = EventBus::new();
    let mut subscriber = bus.subscribe();
    engine.set_bus(bus);
    {
        let mut meter = engine.audio_meter.lock();
        meter.reconfigure_backend(backend);
        meter.live = Some(Live {
            host: AudioMeterHost::new(sidecar, None),
            route: CaptureRoute::new(backend, &MeterTarget::opaque(USB.to_owned())),
            owning_since: None,
        });
        let now = Instant::now();
        meter
            .begin_stream(&MeterMode::ProgramAudio, backend, now)
            .expect("compatible launch");
        meter.confirm_stream(true, now);
        // Keep the legacy host; this target cannot realize a capture on the workstation.
        meter.set_targets(&[target("net", "embedded")]);
    }

    let levels = &engine.streaming_levels;
    levels.note_message(&message);
    engine.audio_meter_tick();
    let program = Event::audio_level(WireOwner::Streaming, None, &level.rms_db, &level.peak_db);
    assert_eq!(subscriber.try_recv().unwrap().params, program);

    sidecar_bus
        .post(gst::message::Error::builder(gst::ResourceError::Read, "idle capture failed").build())
        .expect("post idle sidecar error");
    engine.audio_meter_tick();

    assert_eq!(
        (subscriber.try_recv(), engine.audio_meter_snapshot().await),
        (Err(TryRecvError::Empty), Some(program)),
        "existing and fresh subscribers must not see the idle error as a program gap"
    );

    engine.audio_meter_stream_stopping();
    let mut stopped =
        Event::audio_level_unavailable(cerastream_ipc::events::MeterUnavailableReason::NoDevice);
    if let Event::AudioLevel { seq, .. } = &mut stopped {
        *seq = 1;
    }
    assert_eq!(subscriber.try_recv().unwrap().params, stopped);
    engine.audio_meter_stream_released();
    assert_eq!(engine.audio_meter_snapshot().await, None);
    assert_eq!(subscriber.try_recv(), Err(TryRecvError::Empty));

    // The just-retired bus can have left an unconsumed sample, but the next
    // program has not delivered any level yet.
    levels.note_message(&message);
    engine
        .audio_meter_begin_stream(&MeterMode::ProgramAudio, backend)
        .expect("replacement launch");
    engine.audio_meter_confirm_stream(true);
    engine.audio_meter_tick();
    assert_eq!(
        (subscriber.try_recv(), engine.audio_meter_snapshot().await),
        (Err(TryRecvError::Empty), None)
    );
}

#[tokio::test]
async fn fresh_mix_tail_at_the_deadline_waits_for_all_inputs_without_a_stall() {
    use crate::engine::{Config, Engine, HardwareKind, PROGRAM_LEVEL_ELEMENT};
    use cerastream_ipc::{audio_level::AudioInputLevel, engine::EngineControl, EventBus};
    use tokio::sync::broadcast::error::TryRecvError;

    fn level_message(name: &str, volume: f64) -> (gst::Message, AudioLevel) {
        let pipeline = gst::parse::launch(&format!(
            "audiotestsrc volume={volume} num-buffers=30 ! level name={name} ! fakesink"
        ))
        .expect("synthetic level graph")
        .downcast::<gst::Pipeline>()
        .expect("pipeline");
        let bus = pipeline.bus().expect("level bus");
        pipeline.set_state(gst::State::Playing).expect("PLAYING");
        let message = bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(2),
            &[gst::MessageType::Element],
        );
        pipeline.set_state(gst::State::Null).expect("NULL");
        let message = message.expect("synthetic GStreamer level");
        let reading = AudioLevel::from_structure(message.structure().expect("level payload"))
            .expect("valid tone reading");
        (message, reading)
    }

    gst::init().expect("GStreamer");
    let (tail_msg, tail) = level_message(PROGRAM_LEVEL_ELEMENT, 0.75);
    let (second_msg, second) = level_message("a_in_level_1", 0.35);
    let (primary_msg, primary) = level_message("a_in_level_0", 0.15);
    assert!(primary.rms_db[0] < second.rms_db[0] && second.rms_db[0] < tail.rms_db[0]);

    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let bus = EventBus::new();
    let mut subscriber = bus.subscribe();
    engine.set_bus(bus);
    let now = Instant::now();
    let watchdog_interval = Duration::from_secs(2);
    let started = now.checked_sub(watchdog_interval).expect("test clock");
    *engine.device_registry_guard() = registry(&[("audio0", "usbaudio"), ("audio1", "MINI")], now);
    {
        let mut meter = engine.audio_meter.lock();
        meter
            .begin_stream(&MeterMode::ProgramAudio, AudioBackend::Alsa, now)
            .expect("program launch");
        meter.confirm_stream(true, started);
    }
    let levels = &engine.streaming_levels;
    // The old deadline is already due, but the primary has not delivered yet.
    levels.configure(&["audio1".to_owned(), "audio0".to_owned()]);
    levels.note_message(&tail_msg);
    levels.note_message(&second_msg);
    engine.audio_meter_tick();
    assert_eq!(
        subscriber.try_recv(),
        Err(TryRecvError::Empty),
        "fresh tail delivery with an incomplete mix must not publish a stall or a level"
    );
    assert_eq!(engine.audio_meter_snapshot().await, None);

    // Give the complete frame a fresh tail too, independent of time between ticks.
    levels.note_message(&primary_msg);
    levels.note_message(&tail_msg);
    engine.audio_meter_tick();
    let actual = subscriber.try_recv().expect("complete mix publishes");
    let inputs = [("audio1", primary), ("audio0", second)].map(|(id, level)| AudioInputLevel {
        input_id: id.to_owned(),
        channels: 1,
        rms_db: level.rms_db,
        peak_db: level.peak_db,
    });
    let mut expected = Event::audio_level(
        WireOwner::Streaming,
        Some("card:MINI".to_owned()),
        &tail.rms_db,
        &tail.peak_db,
    );
    if let Event::AudioLevel { inputs: slot, .. } = &mut expected {
        *slot = inputs.to_vec();
    }
    assert_eq!(actual.params, expected);
    assert_eq!(engine.audio_meter_snapshot().await, Some(expected));
}
