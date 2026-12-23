#![cfg(all(feature = "preview", feature = "gst"))]

use cerastream_core::graph::{ElementSpec, GraphSpec, RealizedGraph, Role};
use cerastream_core::preview::{splice_preview, PreviewEncode, PreviewLeg, PreviewLegSpec};
use gst::prelude::*;
use gstreamer as gst;

fn fixture(encode: PreviewEncode) -> RealizedGraph {
    gst::init().unwrap();
    let mut spec = GraphSpec::new();
    let source = spec.push(
        ElementSpec::new("fakesrc")
            .prop("is-live", "true")
            .prop("num-buffers", "4"),
    );
    let encoder = spec.push(ElementSpec::new("identity").with_role(Role::Encoder));
    let sink = spec.push(
        ElementSpec::new("appsink")
            .named("program", Role::ProgramSink)
            .prop("sync", "false"),
    );
    spec.link(source, encoder);
    spec.link(encoder, sink);
    splice_preview(
        &mut spec,
        &PreviewLegSpec {
            encode,
            ..PreviewLegSpec::default()
        },
    )
    .unwrap();
    // Exercise the real splice's topology without requiring silicon or codecs.
    for element in &mut spec.elements {
        if matches!(
            element.name.as_deref(),
            Some("preview_scale" | "preview_enc" | "preview_parse")
        ) {
            element.factory = "identity".into();
            element.props.clear();
        }
        if element.name.as_deref() == Some("preview_annexb") {
            element.props.clear();
        }
    }
    RealizedGraph::realize(&spec).unwrap()
}

fn hardware() -> PreviewEncode {
    PreviewEncode::Hardware {
        factory: "identity".into(),
        properties: Vec::new(),
    }
}

#[test]
fn hardware_shape_recovers_and_locks_idle_subtree_without_blocking_program() {
    // Given the builder's actual no-converter hardware shape.
    let realized = fixture(hardware());
    let pipeline = realized.pipeline();
    assert!(pipeline.by_name("preview_convert").is_none());
    let mut leg = PreviewLeg::from_pipeline(pipeline).expect("hardware preview must recover");
    // When the recovered leg is idled before parent startup.
    leg.deactivate().expect("writable preview valve");
    for name in [
        "preview_q",
        "preview_scale",
        "preview_caps",
        "preview_enc",
        "preview_parse",
        "preview_annexb",
        "preview_sink",
    ] {
        let element = pipeline.by_name(name).unwrap();
        assert!(element.is_locked_state(), "{name}");
        assert_eq!(element.current_state(), gst::State::Null, "{name}");
    }
    assert_program_starts(pipeline);
}

#[test]
fn active_viewer_does_not_hold_program_preroll_until_first_preview_frame() {
    let realized = fixture(hardware());
    let pipeline = realized.pipeline();
    let mut leg = PreviewLeg::from_pipeline(pipeline).unwrap();
    leg.activate().unwrap();

    // Model audio reaching the program sink before video. Keep the viewer
    // active but withhold preview buffers and EOS (which also ends preroll).
    pipeline
        .by_name("preview_valve")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
            |_, _| gst::PadProbeReturn::Drop,
        )
        .unwrap();
    assert_program_starts(pipeline);
}

fn assert_program_starts(pipeline: &gst::Pipeline) {
    pipeline.set_state(gst::State::Playing).unwrap();
    let state = pipeline.state(gst::ClockTime::SECOND);
    let sink = pipeline
        .by_name("program")
        .unwrap()
        .downcast::<gstreamer_app::AppSink>()
        .unwrap();
    let sample = sink.try_pull_sample(gst::ClockTime::SECOND);
    pipeline.set_state(gst::State::Null).unwrap();
    // Then real program flow, not merely a successful set_state call.
    assert_eq!(
        state,
        (
            Ok(gst::StateChangeSuccess::Success),
            gst::State::Playing,
            gst::State::VoidPending
        )
    );
    assert!(sample.is_some());
}

#[test]
fn software_shape_keeps_its_converter_in_the_idle_gate() {
    let realized = fixture(PreviewEncode::default());
    let pipeline = realized.pipeline();
    let mut leg = PreviewLeg::from_pipeline(pipeline).unwrap();
    leg.deactivate().expect("writable preview valve");
    let convert = pipeline.by_name("preview_convert").unwrap();
    assert!(convert.is_locked_state());
    assert_eq!(convert.current_state(), gst::State::Null);
}

#[test]
fn missing_required_element_is_not_a_valid_hardware_shape() {
    let realized = fixture(hardware());
    let pipeline = realized.pipeline();
    pipeline
        .remove(&pipeline.by_name("preview_q").unwrap())
        .unwrap();
    assert!(PreviewLeg::from_pipeline(pipeline).is_none());
}

#[test]
fn missing_software_converter_does_not_recover_a_disconnected_branch() {
    let realized = fixture(PreviewEncode::default());
    let pipeline = realized.pipeline();
    pipeline
        .remove(&pipeline.by_name("preview_convert").unwrap())
        .unwrap();
    assert!(PreviewLeg::from_pipeline(pipeline).is_none());
}
