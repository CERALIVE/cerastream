use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};
use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use std::sync::Arc;

use super::retime_watch::read_retime_counters;
use super::{Leg, Session};

struct StubTransport;

impl Transport for StubTransport {
    fn start(&self, _config: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }

    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        Ok(payload.len())
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(TransportStats::default())
    }

    fn stop(&self) {}
}

fn init() -> bool {
    gst::init().is_ok()
}

fn active_capture_session(rate: gst::Element) -> Session {
    let mut session = Session::fake(Arc::new(StubTransport));
    session.active = "capture".to_string();
    session.legs.push(Leg {
        id: "capture".to_string(),
        sink_pad: rate.static_pad("src").expect("videorate has a src pad"),
        elements: vec![rate],
        is_capture: true,
        held_device: None,
        source_mode: None,
    });
    session
}

fn complete_retime_pipeline(
    input_rate: i32,
    output_rate: i32,
) -> Option<(gst::Pipeline, gst::Element)> {
    let pipeline = gst::Pipeline::new();
    let source = gst::ElementFactory::make("videotestsrc")
        .property("num-buffers", 60i32)
        .build()
        .ok()?;
    let input_caps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("framerate", gst::Fraction::new(input_rate, 1))
                .build(),
        )
        .build()
        .ok()?;
    let rate = gst::ElementFactory::make("videorate").build().ok()?;
    let output_caps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("framerate", gst::Fraction::new(output_rate, 1))
                .build(),
        )
        .build()
        .ok()?;
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .ok()?;
    let chain = [&source, &input_caps, &rate, &output_caps, &sink];
    pipeline.add_many(chain).ok()?;
    gst::Element::link_many(chain).ok()?;
    pipeline.set_state(gst::State::Playing).ok()?;
    let bus = pipeline.bus()?;
    let completed = matches!(
        bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(5),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        ),
        Some(message) if message.type_() == gst::MessageType::Eos
    );
    if !completed {
        let _ = pipeline.set_state(gst::State::Null);
        return None;
    }
    Some((pipeline, rate))
}

#[test]
fn a_30fps_leg_into_a_60fps_session_reports_duplicates() {
    if !init() {
        eprintln!(
            "SKIP a_30fps_leg_into_a_60fps_session_reports_duplicates: GStreamer init failed"
        );
        return;
    }
    let Some((pipeline, rate)) = complete_retime_pipeline(30, 60) else {
        eprintln!("SKIP a_30fps_leg_into_a_60fps_session_reports_duplicates: required GStreamer elements unavailable");
        return;
    };

    let mut session = active_capture_session(rate);
    session.observe_retime();

    let counters = session
        .retime
        .expect("the active capture leg's videorate counters are reported");
    assert!(
        counters.output >= 60,
        "the test flowed at least 60 output frames"
    );
    assert!(counters.duplicated > 0, "30fps to 60fps duplicates frames");
    assert!(
        !session.duplicated_advanced,
        "the first sample establishes a baseline; only a later increase is an advance"
    );
    let _ = pipeline.set_state(gst::State::Null);
}

#[test]
fn a_native_leg_reports_no_duplicates() {
    if !init() {
        eprintln!("SKIP a_native_leg_reports_no_duplicates: GStreamer init failed");
        return;
    }
    let Some((pipeline, rate)) = complete_retime_pipeline(30, 30) else {
        eprintln!(
            "SKIP a_native_leg_reports_no_duplicates: required GStreamer elements unavailable"
        );
        return;
    };

    let mut session = active_capture_session(rate);
    session.observe_retime();

    assert_eq!(
        session.retime.as_ref().map(|counters| counters.duplicated),
        Some(0)
    );
    assert!(!session.duplicated_advanced);
    let _ = pipeline.set_state(gst::State::Null);
}

#[test]
fn a_non_capture_active_leg_reports_no_retime_block() {
    if !init() {
        eprintln!("SKIP a_non_capture_active_leg_reports_no_retime_block: GStreamer init failed");
        return;
    }
    let Some((pipeline, rate)) = complete_retime_pipeline(30, 60) else {
        eprintln!("SKIP a_non_capture_active_leg_reports_no_retime_block: required GStreamer elements unavailable");
        return;
    };
    let mut session = active_capture_session(rate);
    session.legs[0].is_capture = false;

    session.observe_retime();

    assert_eq!(
        session.retime, None,
        "a synthetic/standby/network leg is not capture telemetry"
    );
    assert!(!session.duplicated_advanced);
    let _ = pipeline.set_state(gst::State::Null);
}

mod imp {
    use gstreamer as gst;
    use gstreamer::glib;
    use gstreamer::subclass::prelude::*;

    #[derive(Default)]
    pub struct CounterlessVideoRate;

    #[glib::object_subclass]
    impl ObjectSubclass for CounterlessVideoRate {
        const NAME: &'static str = "CerastreamTestCounterlessVideoRate";
        type Type = super::CounterlessVideoRate;
        type ParentType = gst::Element;
    }

    impl ObjectImpl for CounterlessVideoRate {}
    impl GstObjectImpl for CounterlessVideoRate {}
    impl ElementImpl for CounterlessVideoRate {}
}

glib::wrapper! {
    pub struct CounterlessVideoRate(ObjectSubclass<imp::CounterlessVideoRate>)
        @extends gst::Element, gst::Object;
}

#[test]
fn a_videorate_without_counters_is_absent_not_zero() {
    let element: gst::Element = glib::Object::new::<CounterlessVideoRate>().upcast();

    assert_eq!(
        read_retime_counters(&element),
        None,
        "a missing counter property is unknown, never a fabricated all-zero sample"
    );
}
