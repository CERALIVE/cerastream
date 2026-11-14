//! Opt-in characterization; every daemon and GStreamer connection is private.
//! See docs/notes/audio-clock-characterization.md for prerequisites and verdicts.

#[path = "../src/engine/audio_bridge.rs"]
mod audio_bridge;
#[path = "../src/engine/encode/elements.rs"]
mod encode;
#[path = "real_pipewire/graph.rs"]
mod graph;
#[path = "real_pipewire/handover.rs"]
mod handover;
#[path = "real_pipewire/session.rs"]
mod session;

use gstreamer as gst;
use gstreamer::prelude::*;

#[test]
fn c1_virtual_capture_drives_the_stream() {
    session::run("c1_virtual_capture_drives_the_stream", false, |session| {
        let pipeline = capture(false);
        session.graph.wait_running();
        let drivers = session.graph.drivers();
        println!("C1 PASS: {drivers:?}");
        assert_eq!(drivers.source, "cerastream-test-source");
        assert_eq!(drivers.stream, "cerastream-test-source");
        drop(pipeline);
    });
}

#[test]
fn c2_stream_group_moves_both_nodes_to_dummy() {
    session::run(
        "c2_stream_group_moves_both_nodes_to_dummy",
        false,
        |session| {
            let pipeline = capture(true);
            session.graph.wait_running();
            let drivers = session.graph.drivers();
            let follows = drivers.both_dummy();
            println!("C2 {}: {drivers:?}", if follows { "PASS" } else { "FAIL" });
            assert!(
                follows,
                "stream grouping changed; revisit the recorded C2 verdict"
            );
            drop(pipeline);
        },
    );
}

#[test]
fn c3_delayed_program_receives_one_second_old_audio() {
    session::run(
        "c3_delayed_program_receives_one_second_old_audio",
        false,
        |_| handover::characterize(),
    );
}

#[test]
fn c4_source_group_moves_both_nodes_to_dummy() {
    session::run(
        "c4_source_group_moves_both_nodes_to_dummy",
        true,
        |session| {
            let pipeline = capture(false);
            session.graph.wait_running();
            let drivers = session.graph.drivers();
            let follows = drivers.both_dummy();
            println!("C4 {}: {drivers:?}", if follows { "PASS" } else { "FAIL" });
            assert!(
                follows,
                "source grouping changed; revisit the recorded C4 verdict"
            );
            drop(pipeline);
        },
    );
}

pub struct Pipeline(pub gst::Pipeline);

impl Pipeline {
    pub fn play(&self) {
        self.0.set_state(gst::State::Playing).expect("PLAYING");
        let (result, state, _) = self.0.state(gst::ClockTime::from_seconds(5));
        result.expect("bounded state-changed wait");
        assert_eq!(state, gst::State::Playing);
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.0.set_state(gst::State::Null).expect("NULL");
        let (result, state, _) = self.0.state(gst::ClockTime::from_seconds(5));
        result.expect("bounded NULL wait");
        assert_eq!(state, gst::State::Null);
        println!("CLEANUP GStreamer pipeline NULL");
    }
}

fn capture(group: bool) -> Pipeline {
    gst::init().expect("GStreamer");
    let pipeline = Pipeline(gst::Pipeline::new());
    let source = gst::ElementFactory::make("pipewiresrc")
        .property("target-object", "cerastream-test-source")
        .property("client-name", "cerastream-test-stream")
        .build()
        .expect("pipewiresrc");
    if group {
        let props = "props,node.group=(string)pipewire.dummy"
            .parse::<gst::Structure>()
            .expect("stream properties");
        source.set_property("stream-properties", props);
    }
    let filter = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            "audio/x-raw,format=F32LE,rate=48000,channels=2"
                .parse::<gst::Caps>()
                .unwrap(),
        )
        .build()
        .unwrap();
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()
        .unwrap();
    pipeline.0.add_many([&source, &filter, &sink]).unwrap();
    gst::Element::link_many([&source, &filter, &sink]).unwrap();
    pipeline.play();
    pipeline
}
