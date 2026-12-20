use cerastream_core::config::{AudioBackend, Config};
use cerastream_core::graph::{ElementSpec, GraphSpec, Role};
use cerastream_core::sources::{InputKind, SourceSpec};
use cerastream_hal::HardwareKind;
use cerastream_ipc::events::CaptureState;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::AppSink;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::engine::{audio, network, session, Engine, Session};

use super::super::{registry, request, two_cameras, CaptureErrorRouter, StartOrigin, SERIAL};
use super::{camera, teardown, wait_for_output, BOUND, STANDBY_LEG_ID};

#[test]
fn live_eos_clean_camera_loss_routes_to_survivor_then_standby() {
    let mut matrix = two_cameras("a-cam");
    let (pipeline, program) = session_output(&matrix);
    let router = CaptureErrorRouter::live(Arc::clone(&matrix.engine.inner));
    let program_pad = program.static_pad("sink").unwrap();
    wait_for_output(&program_pad);
    for (ended, select, state, lost) in [
        ("a-cam", "b-cam", CaptureState::Degraded, &["a-cam"][..]),
        (
            "b-cam",
            STANDBY_LEG_ID,
            CaptureState::Standby,
            &["a-cam", "b-cam"][..],
        ),
    ] {
        let tail = camera_tail(&matrix, ended);
        assert!(tail.push_event(gst::event::Eos::new()));
        let message = read_camera_end(&pipeline);
        let gst::MessageView::Error(error) = message.view() else {
            panic!("camera EOS escaped to the program");
        };
        if let Some(event) = router.route(message.src(), &error.error().to_string()) {
            matrix.engine.publish(event);
        }
        matrix.checkpoint(state, select, lost);
    }
}

#[test]
fn live_eos_stop_drains_when_camera_loss_has_not_routed() {
    let matrix = two_cameras("a-cam");
    let (pipeline, program) = session_output(&matrix);
    wait_for_output(&program.static_pad("sink").unwrap());
    let tail = camera_tail(&matrix, "a-cam");
    assert!(tail.push_event(gst::event::Eos::new()));
    assert_eq!(read_camera_end(&pipeline).type_(), gst::MessageType::Error);
    // Hold the bus router off: Stop wins the race while the dead input is selected.
    drain_contained_input(&pipeline, &program);
}

#[test]
fn live_eos_stop_drains_passthrough_built_with_an_encoded_camera() {
    let _serial = SERIAL.lock();
    gst::init().unwrap();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    *engine.device_registry.lock().unwrap() = registry(vec![camera("camera:one", "video/x-h264")]);
    let params = request("camera:one");
    let resolved = session::resolve_session_encode(HardwareKind::Generic, &params).unwrap();
    resolved
        .probed
        .set(camera("camera:one", "video/x-h264"))
        .unwrap();
    let mut encoded = GraphSpec::new();
    encoded.push(
        ElementSpec::new("videotestsrc")
            .with_role(Role::VideoSource)
            .prop("is-live", "true"),
    );
    encoded.push(ElementSpec::caps(
        "video/x-raw,format=I420,width=852,height=480,framerate=30/1",
    ));
    encoded.push(ElementSpec::new("x264enc").prop("tune", "zerolatency"));
    encoded.link(0, 1);
    encoded.link(1, 2);
    let mut source = SourceSpec::build(InputKind::UvcH264 {
        index: None,
        resolution: None,
        framerate: None,
        profile_high: false,
    });
    source.video.as_mut().unwrap().element = 2;
    source.elements = encoded.elements;
    source.links = encoded.links;
    let session = LivePassthrough(
        engine
            .build_passthrough_session(
                &params,
                &resolved,
                &source,
                (0, None),
                StartOrigin::Operator,
            )
            .unwrap(),
    );
    let pipeline = &session.0.pipeline;
    let program = &session.0.program_sink;
    pipeline.set_state(gst::State::Playing).unwrap();
    // The first program buffer arrives while the appsink is still prerolling. A
    // camera ending then posts its error into the pending state change, which
    // GStreamer abandons: the appsink never plays, so no EOS can drain.
    assert_eq!(
        pipeline.state(gst::ClockTime::try_from(BOUND).unwrap()).1,
        gst::State::Playing
    );
    wait_for_output(&program.static_pad("sink").unwrap());
    let source = pipeline
        .iterate_elements()
        .into_iter()
        .map(Result::unwrap)
        .find(|element| {
            element
                .factory()
                .is_some_and(|f| f.name() == "videotestsrc")
        })
        .unwrap();
    assert!(source.send_event(gst::event::Eos::new()));
    assert_eq!(read_camera_end(pipeline).type_(), gst::MessageType::Error);
    drain_contained_input(pipeline, program);
}

struct LivePassthrough(Session);
impl Drop for LivePassthrough {
    fn drop(&mut self) {
        self.0.pipeline.set_state(gst::State::Null).unwrap();
    }
}

#[test]
fn live_eos_stop_drains_selected_alsa_before_silence_takes_over() {
    let matrix = two_cameras("a-cam");
    let (pipeline, program) = session_output(&matrix);
    pipeline.set_state(gst::State::Null).unwrap();
    let source = gst::ElementFactory::make("audiotestsrc")
        .property("is-live", true)
        .build()
        .unwrap();
    let injected = source.clone();
    let audio = audio::attach_device_audio_with_factory(
        &pipeline,
        &pipeline.by_name("mux").unwrap(),
        audio::DeviceAudioAttach {
            device_id: "synthetic",
            device: &audio::ResolvedAudioDevice::new(AudioBackend::Alsa, "synthetic", "synthetic"),
            branch: &network::NetworkAudioBranch {
                encoder: "opusenc",
                parser: "opusparse",
            },
            delay_ms: 0,
        },
        Arc::new(move |_| Ok(injected.clone())),
    )
    .unwrap();
    let capture = source.parent().unwrap().downcast::<gst::Bin>().unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    wait_for_output(&program.static_pad("sink").unwrap());
    assert_eq!(audio.active_id(), "synthetic");
    assert!(capture
        .static_pad("src")
        .unwrap()
        .push_event(gst::event::Eos::new()));
    drain_contained_input(&pipeline, &program);
}

fn session_output(matrix: &super::Matrix) -> (gst::Pipeline, gst::Element) {
    let inner = matrix.engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    (session.pipeline.clone(), session.program_sink.clone())
}

fn camera_tail(matrix: &super::Matrix, input_id: &str) -> gst::Pad {
    let inner = matrix.engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    let leg = session.legs.iter().find(|leg| leg.id == input_id).unwrap();
    assert_eq!(
        session
            .switch
            .as_ref()
            .unwrap()
            .property::<gst::Pad>("active-pad"),
        leg.sink_pad
    );
    leg.sink_pad.peer().unwrap()
}

fn read_camera_end(pipeline: &gst::Pipeline) -> gst::Message {
    pipeline
        .bus()
        .unwrap()
        .timed_pop_filtered(
            gst::ClockTime::try_from(BOUND).unwrap(),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        )
        .expect("clean camera EOS produced neither an attributed error nor a program EOS")
}

fn drain_contained_input(pipeline: &gst::Pipeline, program: &gst::Element) {
    let sink = program.clone().downcast::<AppSink>().unwrap();
    assert!(!sink.is_eos(), "capture EOS escaped before retirement");
    let outcome = teardown::drain_pipeline_eos(
        pipeline,
        program,
        Instant::now() + Duration::from_millis(teardown::DRAIN_EOS_MS),
    )
    .unwrap();
    assert!(
        matches!(outcome, teardown::DrainOutcome::Complete),
        "retirement did not drain the ended input: {outcome:?}"
    );
    assert!(sink.is_eos());
}
