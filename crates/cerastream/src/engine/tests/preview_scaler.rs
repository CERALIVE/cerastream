use super::resolve_preview_encode;
use cerastream_core::graph::{ElementSpec, GraphSpec, Role};
use cerastream_core::preview::splice_preview;
use cerastream_hal::{
    preview_encoder_for, BitrateUnit, Codec, HardwareKind, HeaderEmission, KeyframeIntervalUnit,
    PreviewBitrateProperty, PreviewCapsContract, PreviewDimensionSource, PreviewEncoderSpec,
    PreviewFramerateHandling, PreviewKeyframeContract,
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

    let leg = resolution
        .leg_spec(HardwareKind::Generic)
        .expect("an encoder");
    splice_preview(&mut graph, &leg).expect("splice");

    let scaler = graph
        .elements
        .iter()
        .find(|element| element.name.as_deref() == Some("preview_scale"))
        .expect("preview scaler");
    assert_eq!(scaler.factory, "alternate_preview_scaler");
}

#[test]
fn software_and_rk3588_preview_scalers_reach_the_spliced_elements() {
    gstreamer::init().expect("gst init");
    let rk3588 = preview_encoder_for(HardwareKind::Rk3588).expect("RK3588 preview descriptor");
    // Use the installed encoder for preflight while retaining RK3588's scaler.
    let host_rk3588 = PreviewEncoderSpec {
        element: "x264enc",
        bitrate: PreviewBitrateProperty {
            property: "bitrate",
            unit: BitrateUnit::KilobitsPerSecond,
            scale_divisor: 1000,
        },
        keyframe: PreviewKeyframeContract {
            interval_property: "key-int-max",
            ..rk3588.keyframe
        },
        static_properties: &[],
        ..rk3588
    };
    let missing = PreviewEncoderSpec {
        element: "no-such-preview-encoder",
        ..rk3588
    };
    // A missing hardware factory yields no preview leg, never a software one.
    assert!(
        resolve_preview_encode(Some(missing), PreviewEncodeMode::Hardware, 15)
            .leg_spec(HardwareKind::Rk3588)
            .is_none(),
        "missing factory"
    );
    for (case, descriptor, requested, hardware, expected) in [
        (
            "no capability",
            None,
            PreviewEncodeMode::Hardware,
            false,
            "videoscale",
        ),
        (
            "software request",
            Some(rk3588),
            PreviewEncodeMode::Software,
            false,
            "videoscale",
        ),
        (
            "RK3588 hardware",
            Some(host_rk3588),
            PreviewEncodeMode::Hardware,
            true,
            "rgaconvert",
        ),
    ] {
        let resolution = resolve_preview_encode(descriptor, requested, 15);
        assert_eq!(resolution.is_hardware(), hardware, "{case}");
        let mut graph = GraphSpec::new();
        let source = graph.push(ElementSpec::new("videotestsrc"));
        let encoder = graph.push(ElementSpec::new("x264enc").with_role(Role::Encoder));
        graph.link(source, encoder);

        let leg = resolution
            .leg_spec(HardwareKind::Rk3588)
            .expect("an encoder");
        splice_preview(&mut graph, &leg).expect("splice");

        let scaler = graph
            .elements
            .iter()
            .find(|element| element.name.as_deref() == Some("preview_scale"))
            .expect("preview scaler");
        assert_eq!(scaler.factory, expected, "{case}");
    }
}
