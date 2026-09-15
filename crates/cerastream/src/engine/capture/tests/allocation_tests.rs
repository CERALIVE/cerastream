use std::{str::FromStr, time::Duration};

use cerastream_core::graph::{ElementSpec, Framerate, GraphSpec, Overrides, Resolution};
use cerastream_hal::HardwareKind;
use gstreamer as gst;

use super::super::encode::leg_output_caps;
use super::{
    build_capture_leg_spec, build_capture_leg_spec_with_converter_probe, probe_capture_leg_spec,
};
use super::{InputKind, LegReadiness};

#[test]
fn encoderless_probe_requests_dmabuf_without_changing_the_live_graph() {
    // Given the HAL promises NV12 DMA-BUF, including when the sink supplies no pool.
    gst::init().expect("GStreamer");
    let output = "video/x-raw,format=NV12,width=640,height=480,framerate=30/1";
    let source = InputKind::HdmiV4l2 {
        device: "/dev/fixture-hdmi".into(),
    };

    let graph =
        build_capture_leg_spec_with_converter_probe(&source, output, HardwareKind::Rk3588, true)
            .expect("capture graph");
    let original = graph.clone();

    // When adapted for an appsink with no encoder pool.
    let probe = super::probe_caps::for_sink(&graph).expect("probe caps");
    let output = probe
        .elements
        .iter()
        .rev()
        .find_map(|element| element.prop_value("caps"))
        .expect("normalization caps");
    let caps = gst::Caps::from_str(output).expect("valid caps");

    // Then the converter may allocate its own DMA-BUF pool, not system memory.
    assert!(
        caps.features(0)
            .expect("caps features")
            .contains("memory:DMABuf"),
        "normalization erased its DMA-BUF contract: {caps}"
    );
    assert_eq!(
        caps.structure(0).unwrap().get::<String>("format").unwrap(),
        "NV12"
    );
    assert_eq!(graph, original, "live graph must remain unchanged");
}

#[test]
fn live_normalization_retains_mpp_compatible_caps() {
    // Given the installed MPP importer accepts mappable DMA-BUFs under plain caps.
    gst::init().expect("GStreamer");

    // When preparing the shared live graph rather than the encoder-less probe.
    let output = leg_output_caps(&Overrides::default(), HardwareKind::Rk3588, None);
    let caps = gst::Caps::from_str(&output).expect("caps");

    // Then a probe-specific memory requirement cannot make the live pads unlinkable.
    assert!(caps.features(0).unwrap().contains("memory:SystemMemory"));
}

#[test]
fn encoderless_probe_keeps_software_caps_unchanged() {
    // Given a software graph with no RGA allocation contract.
    gst::init().expect("GStreamer");
    let output = leg_output_caps(&Overrides::default(), HardwareKind::Generic, None);
    let graph = build_capture_leg_spec(
        &InputKind::HdmiV4l2 {
            device: "/dev/fixture".into(),
        },
        &output,
        HardwareKind::Generic,
    )
    .expect("software graph");

    // When adapted for the appsink probe.
    let probe = super::probe_caps::for_sink(&graph).expect("probe caps");

    // Then the software path is unchanged.
    assert_eq!(probe, graph);
}

#[test]
fn probe_caps_preserve_source_caps_metadata_and_non_raw_alternatives() {
    // Given raw output with a metadata feature and an unrelated caps alternative.
    gst::init().expect("GStreamer");
    let mut graph = GraphSpec::new();
    graph.push(ElementSpec::caps("video/x-raw,format=NV16"));
    graph.push(ElementSpec::new("rgaconvert"));
    graph.push(ElementSpec::caps(
        "video/x-raw(memory:SystemMemory,meta:GstVideoOverlayComposition),format=NV12,colorimetry=bt709;video/x-h264",
    ));
    let original = gst::Caps::from_str(graph.elements[2].prop_value("caps").unwrap()).unwrap();

    // When only the converter's raw SystemMemory output is adapted.
    let probe = super::probe_caps::for_sink(&graph).expect("probe caps");
    let caps = gst::Caps::from_str(probe.elements[2].prop_value("caps").unwrap()).unwrap();

    // Then source negotiation, media fields and unrelated features survive.
    assert_eq!(probe.elements[0], graph.elements[0]);
    assert_eq!(caps.structure(0), original.structure(0));
    assert!(caps
        .features(0)
        .unwrap()
        .contains("meta:GstVideoOverlayComposition"));
    assert!(caps.features(0).unwrap().contains("memory:DMABuf"));
    assert!(caps.features(1).unwrap().contains("memory:SystemMemory"));
}

#[test]
#[ignore = "requires BOARD_HDMI_DEVICE on a real RK3588 with the production RGA plugin"]
fn hdmi_capture_probe_produces_a_frame_without_an_encoder_pool() {
    // Given an explicitly selected, locked real HDMI input and no downstream encoder.
    let device = std::env::var("BOARD_HDMI_DEVICE").expect("explicit board capture device");
    let overrides = Overrides {
        resolution: Some(Resolution::P2160),
        framerate: Some(Framerate::F5994),
        ..Overrides::default()
    };
    let output = leg_output_caps(&overrides, HardwareKind::Rk3588, None);
    let graph = build_capture_leg_spec(
        &InputKind::HdmiV4l2 { device },
        &output,
        HardwareKind::Rk3588,
    )
    .expect("real HDMI graph");
    assert!(graph.factories().contains_key("rgaconvert"));
    assert!(!graph.factories().contains_key("mpph265enc"));
    assert!(!graph.factories().contains_key("mpph264enc"));

    // When the production appsink-terminated preflight actually runs.
    let readiness = probe_capture_leg_spec(&graph, Duration::from_secs(3)).expect("probe");

    // Then a real frame must arrive; PLAYING alone cannot satisfy readiness.
    assert_eq!(readiness, LegReadiness::Playable);
}

#[test]
fn non_hdmi_leg_keeps_resolved_colorimetry_at_normalized_output() {
    gst::init().expect("GStreamer");
    let overrides = Overrides {
        resolution: Some(Resolution::P2160),
        framerate: Some(Framerate::F5994),
        ..Overrides::default()
    };
    let source = InputKind::Camlink { device: None };
    for platform in [HardwareKind::Generic, HardwareKind::Rk3588] {
        for expected in ["bt709", "2:4:7:1", "1:4:7:1"] {
            let output = leg_output_caps(&overrides, platform, Some(expected));
            let graph =
                build_capture_leg_spec_with_converter_probe(&source, &output, platform, true)
                    .expect("non-HDMI normalization");
            let terminal = graph
                .elements
                .iter()
                .rev()
                .find_map(|element| element.prop_value("caps"))
                .expect("terminal capsfilter");
            let caps = gst::Caps::from_str(terminal).unwrap();
            let structure = caps.structure(0).unwrap();
            assert_eq!(
                structure.get::<String>("colorimetry").ok().as_deref(),
                Some(expected)
            );
            assert_eq!(structure.get::<i32>("width").unwrap(), 3840);
            assert_eq!(structure.get::<i32>("height").unwrap(), 2160);
            assert_eq!(
                structure.get::<gst::Fraction>("framerate").unwrap(),
                gst::Fraction::new(60000, 1001)
            );
        }
    }
}

#[test]
fn unresolved_leg_colorimetry_is_not_inferred_from_geometry_or_platform() {
    gst::init().expect("GStreamer");
    for platform in [HardwareKind::Generic, HardwareKind::Rk3588] {
        for resolution in [Resolution::P480, Resolution::P2160] {
            let overrides = Overrides {
                resolution: Some(resolution),
                ..Overrides::default()
            };
            let output = leg_output_caps(&overrides, platform, None);
            let caps = gst::Caps::from_str(&output).unwrap();
            assert!(!caps.structure(0).unwrap().has_field("colorimetry"));
        }
    }
}
