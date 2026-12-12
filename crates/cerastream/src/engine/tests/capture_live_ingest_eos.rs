use std::sync::Arc;

use cerastream_hal::HardwareKind;
use cerastream_ipc::events::CaptureState;
use gst::prelude::*;
use gstreamer as gst;

use crate::engine::{network, platform_plan::PlatformPlan, Leg};

use super::{wait_for_output, STANDBY_LEG_ID};

#[test]
fn live_eos_from_rtmp_keeps_program_live() {
    ingest_eos(false);
}

#[test]
fn live_eos_from_srt_keeps_program_live() {
    ingest_eos(true);
}

fn ingest_eos(fatal_read: bool) {
    let matrix = super::super::two_cameras("a-cam");
    let (pipeline, switch, sink, source, input_pad) = {
        let mut inner = matrix.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        let pipeline = &session.pipeline;
        pipeline.set_state(gst::State::Null).unwrap();
        let switch = session.switch.as_ref().unwrap();
        let (head, pad) = network::build_network_video_branch(
            pipeline,
            switch,
            &matrix.output_caps.lock().unwrap().parse().unwrap(),
            session.legs.len(),
            PlatformPlan::new(HardwareKind::Generic),
        )
        .unwrap();
        let src = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        pipeline.add(&src).unwrap();
        src.static_pad("src").unwrap().link(&head).unwrap();
        let id = "ingest";
        session.switch_engine.add_source(id).unwrap();
        session.switch_engine.pre_rolled(id).unwrap();
        session.switch_engine.switch_to(id).unwrap();
        session.active = id.to_string();
        session.rebind = None;
        session.legs.push(Leg {
            id: id.into(),
            sink_pad: pad.clone(),
            elements: Vec::new(),
            is_capture: false,
            held_device: None,
            source_mode: None,
        });
        (
            pipeline.clone(),
            switch.clone(),
            session.program_sink.clone(),
            src,
            pad,
        )
    };
    pipeline.set_state(gst::State::Playing).unwrap();
    let appsink = sink.downcast::<gstreamer_app::AppSink>().unwrap();
    let program = appsink.static_pad("sink").unwrap();
    wait_for_output(&program);
    switch.set_property("active-pad", &input_pad);
    wait_for_output(&program);
    assert_eq!(switch.property::<gst::Pad>("active-pad"), input_pad);
    let bus = pipeline.bus().unwrap();
    if fatal_read {
        let head = source.static_pad("src").unwrap().peer().unwrap();
        head.add_probe(gst::PadProbeType::BUFFER, |_, info| {
            info.flow_res = Err(gst::FlowError::Error);
            gst::PadProbeReturn::Handled
        })
        .unwrap();
        assert!(bus
            .timed_pop_filtered(gst::ClockTime::from_seconds(3), &[gst::MessageType::Error])
            .is_some());
    } else {
        assert!(source.send_event(gst::event::Eos::new()));
    }
    let message = bus
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(3),
            &[gst::MessageType::Element, gst::MessageType::Eos],
        )
        .unwrap_or_else(|| {
            panic!(
                "no ingest notification; live appsink EOS: {}",
                appsink.is_eos()
            )
        });
    assert_eq!(
        message.type_(),
        gst::MessageType::Element,
        "ingest ended the MPEG-TS program (live appsink EOS: {})",
        appsink.is_eos()
    );
    assert_eq!(message.src(), Some(input_pad.upcast_ref()));
    let router = super::super::CaptureErrorRouter::live(Arc::clone(&matrix.engine.inner));
    assert!(router.route_ingest_end(message.src()).is_some());
    assert_ne!(switch.property::<gst::Pad>("active-pad"), input_pad);
    wait_for_output(&program);
    matrix.assert_capture(CaptureState::Standby, STANDBY_LEG_ID, &[]);
}
