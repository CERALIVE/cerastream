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
