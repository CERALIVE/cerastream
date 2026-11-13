use super::resolve_preview_encode;
use cerastream_core::graph::{ElementSpec, GraphSpec, Role};
use cerastream_core::preview::splice_preview;
use cerastream_hal::{
    BitrateUnit, Codec, HardwareKind, HeaderEmission, KeyframeIntervalUnit, PreviewBitrateProperty,
    PreviewCapsContract, PreviewDimensionSource, PreviewEncoderSpec, PreviewFramerateHandling,
    PreviewKeyframeContract,
};
use cerastream_ipc::messages::PreviewEncodeMode;

#[test]
fn the_descriptor_scaler_reaches_the_spliced_preview_element() {
    gstreamer::init().expect("gst init");
    let descriptor = PreviewEncoderSpec {
        element: "x264enc",
        scaler: "alternate_preview_scaler",
        codec: Codec::H264,
        bitrate: PreviewBitrateProperty {
            property: "bitrate",
            unit: BitrateUnit::KilobitsPerSecond,
            scale_divisor: 1000,
        },
        keyframe: PreviewKeyframeContract {
            interval_property: "key-int-max",
            interval_unit: KeyframeIntervalUnit::Frames,
            headers: HeaderEmission::ParserRepeatsHeaders,
        },
        caps: PreviewCapsContract {
            input_format: "I420",
            dimensions: PreviewDimensionSource::SinkCaps,
            framerate: PreviewFramerateHandling::InheritUpstream,
            dimension_alignment: 2,
        },
        static_properties: &[],
    };
    let resolution = resolve_preview_encode(Some(descriptor), PreviewEncodeMode::Hardware, 15);
    assert!(
        resolution.is_hardware(),
        "the descriptor must pass preflight"
    );
    let mut graph = GraphSpec::new();
    let source = graph.push(ElementSpec::new("videotestsrc"));
    let encoder = graph.push(ElementSpec::new("x264enc").with_role(Role::Encoder));
    graph.link(source, encoder);

    splice_preview(&mut graph, &resolution.leg_spec(HardwareKind::Generic)).expect("splice");

    let scaler = graph
        .elements
        .iter()
        .find(|element| element.name.as_deref() == Some("preview_scale"))
        .expect("preview scaler");
    assert_eq!(scaler.factory, "alternate_preview_scaler");
}
