//! Byte-exact production assembly, independent of installed media plugins.
//! The RK3588 HDMI case below records the generic capture leg: this spec seam
//! does not enter the device-probing HDMI-RX branch of build_capture_leg_spec.

use std::fmt::Write;
use std::fs;
use std::path::PathBuf;

use cerastream_core::config::AudioBackend;
use cerastream_core::graph::{self, ElementSpec, Framerate, GraphSpec, Overrides, Resolution};
use cerastream_core::preview::{
    splice_preview, PreviewEncode, PreviewLegSpec, PREVIEW_BITRATE_BPS,
};
use cerastream_core::sources::{InputKind, SRT_INGEST_DEFAULT_PORT};
use cerastream_hal::{
    DecoderClass, DetectedDecoder, HardwareKind, KeyframeIntervalUnit, PreviewDimensionSource,
};
use cerastream_ipc::messages::{CompositionLayout, StartParams};

use super::capture::{build_capture_leg_spec_with_probes, CaptureLegSpecError};
use super::encode::{build_composition_tail_spec, build_encode_tail_spec, leg_output_caps};
use super::network::network_video_branch_plan;
use super::pipeline::synthetic_leg_plan;
use super::session::resolve_session_encode_with_audio_backend;

const PLATFORMS: [HardwareKind; 4] = [
    HardwareKind::Generic,
    HardwareKind::Jetson,
    HardwareKind::N100,
    HardwareKind::Rk3588,
];

fn params(codec: &str) -> StartParams {
    serde_json::from_value(serde_json::json!({
        "pipeline": "test",
        "codec": codec,
        "srt": { "host": "127.0.0.1", "port": 9000, "latency_ms": 200 },
        "bitrate": { "min_bitrate": 500, "max_bitrate": 6000, "balancer": "adaptive" }
    }))
    .expect("fixed start params")
}

fn tail(platform: HardwareKind, codec: &str) -> Result<GraphSpec, cerastream_ipc::EngineError> {
    let resolved = resolve_session_encode_with_audio_backend(
        platform,
        &params(codec),
        AudioBackend::Alsa,
        None,
    )?;
    build_encode_tail_spec(&resolved.base, resolved.video)
}

fn assert_snapshot(name: &str, actual: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/assembly-freeze")
        .join(format!("{name}.pipeline"));
    if std::env::var_os("UPDATE_FIXTURES").is_some() {
        fs::create_dir_all(path.parent().expect("fixture directory")).expect("create fixtures");
        fs::write(&path, actual).expect("write fixture");
        return;
    }
    let expected = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("missing fixture {}: {error}", path.display()));
    if actual != expected {
        for (index, (expected, actual)) in expected.lines().zip(actual.lines()).enumerate() {
            if expected != actual {
                panic!(
                    "assembly snapshot mismatch for {name}.pipeline:\n  line {}:\n  - expected: {expected}\n  + actual:   {actual}",
                    index + 1
                );
            }
        }
        panic!(
            "assembly snapshot mismatch for {name}.pipeline: expected {} bytes, actual {} bytes",
            expected.len(),
            actual.len()
        );
    }
}

#[test]
fn assembly_freeze_encode_tails() {
    for platform in PLATFORMS {
        for codec in ["h264", "h265"] {
            let actual = match tail(platform, codec) {
                Ok(tail) => graph::render_launch_string(&tail),
                Err(error) => format!("UNSUPPORTED: {error}\n"),
            };
            assert_snapshot(&format!("{platform:?}-tail-{codec}"), &actual);
        }
    }
}

#[test]
fn assembly_freeze_composition_tails() {
    let resolved = resolve_session_encode_with_audio_backend(
        HardwareKind::Rk3588,
        &params("h265"),
        AudioBackend::Alsa,
        None,
    )
    .expect("RK3588 encode inputs");
    for layout in [
        CompositionLayout::PipTopLeft,
        CompositionLayout::PipTopRight,
        CompositionLayout::PipBottomLeft,
        CompositionLayout::PipBottomRight,
        CompositionLayout::PbpLeftRight,
        CompositionLayout::PbpTopBottom,
    ] {
        let tail = build_composition_tail_spec(
            &resolved.base,
            resolved.video,
            layout,
            &resolved.overrides,
        )
        .expect("composition tail");
        assert_snapshot(
            &format!("Rk3588-composition-{}", layout.as_str()),
            &graph::render_launch_string(&tail),
        );
    }
}

#[test]
fn assembly_freeze_preview_tails() {
    for platform in PLATFORMS {
        let native = cerastream_hal::profile(platform)
            .capture_normalization()
            .feeds_encoder_natively();
        let mut previews = vec![(
            "software",
            PreviewLegSpec {
                program_input_is_encoder_native: native,
                ..PreviewLegSpec::default()
            },
        )];
        if let Some(spec) = cerastream_hal::preview_encoder_for(platform) {
            let mut properties: Vec<_> = spec
                .static_properties
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect();
            let key_int_max = 15;
            let interval = match spec.keyframe.interval_unit {
                KeyframeIntervalUnit::Frames => key_int_max,
                KeyframeIntervalUnit::Milliseconds => key_int_max * 1000 / 30,
            };
            properties.push((
                spec.keyframe.interval_property.to_string(),
                interval.to_string(),
            ));
            properties.push((
                spec.bitrate.property.to_string(),
                spec.bitrate.value_for(PREVIEW_BITRATE_BPS).to_string(),
            ));
            if let PreviewDimensionSource::EncoderProperties {
                width_property,
                height_property,
            } = spec.caps.dimensions
            {
                properties.push((width_property.to_string(), "640".to_string()));
                properties.push((height_property.to_string(), "360".to_string()));
            }
            previews.push((
                "hardware",
                PreviewLegSpec {
                    scaler: spec.scaler,
                    encode: PreviewEncode::Hardware {
                        factory: spec.element.to_string(),
                        properties,
                    },
                    program_input_is_encoder_native: native,
                    ..PreviewLegSpec::default()
                },
            ));
        }
        for codec in ["h264", "h265"] {
            for (mode, preview) in &previews {
                let actual = match tail(platform, codec) {
                    Ok(mut tail) => {
                        splice_preview(&mut tail, preview).expect("preview splice");
                        graph::render_launch_string(&tail)
                    }
                    Err(error) => format!("UNSUPPORTED: {error}\n"),
                };
                assert_snapshot(&format!("{platform:?}-preview-{mode}-{codec}"), &actual);
            }
        }
    }
}

#[test]
fn assembly_freeze_custom_composition_tail() {
    let resolved = resolve_session_encode_with_audio_backend(
        HardwareKind::Rk3588,
        &params("h265"),
        AudioBackend::Alsa,
        None,
    )
    .expect("RK3588 encode inputs");
    let tail = build_composition_tail_spec(
        &resolved.base,
        resolved.video,
        CompositionLayout::Custom,
        &resolved.overrides,
    )
    .expect("custom composition tail");
    assert_snapshot(
        "Rk3588-composition-custom",
        &graph::render_launch_string(&tail),
    );
}

fn output_caps(platform: HardwareKind) -> String {
    leg_output_caps(
        &Overrides {
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
            ..Overrides::default()
        },
        platform,
    )
}

pub(super) fn capture_kinds() -> [InputKind; 5] {
    [
        InputKind::HdmiV4l2 {
            device: "/dev/video0".to_string(),
        },
        InputKind::Camlink {
            device: Some("/dev/video1".to_string()),
        },
        InputKind::Mjpeg {
            device: Some("/dev/video2".to_string()),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
        },
        InputKind::UvcH264 {
            index: Some("0".to_string()),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
            profile_high: false,
        },
        InputKind::UvcH265 {
            index: Some("0".to_string()),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
        },
    ]
}

pub(super) fn decoders(platform: HardwareKind) -> Vec<DetectedDecoder> {
    use DecoderClass::{Hardware, Software};
    let candidates: &[(&str, DecoderClass)] = match platform {
        HardwareKind::Generic => &[
            ("avdec_h264", Software),
            ("avdec_h265", Software),
            ("jpegdec", Software),
        ],
        HardwareKind::Jetson => &[("nvv4l2decoder", Hardware), ("jpegdec", Software)],
        HardwareKind::N100 => &[
            ("qsvh264dec", Hardware),
            ("qsvh265dec", Hardware),
            ("vajpegdec", Hardware),
        ],
        HardwareKind::Rk3588 => &[("mppvideodec", Hardware), ("mppjpegdec", Hardware)],
    };
    candidates
        .iter()
        .map(|(factory, class)| DetectedDecoder::new(*factory, *class, 256))
        .collect()
}

fn render_capture(result: Result<GraphSpec, CaptureLegSpecError>) -> String {
    match result {
        Ok(graph) => graph::render_launch_string(&graph),
        Err(CaptureLegSpecError::Unavailable(cause)) => format!("UNAVAILABLE: {cause:?}\n"),
        Err(CaptureLegSpecError::Engine(error)) => format!("ERROR: {error}\n"),
    }
}

#[test]
fn assembly_freeze_capture_legs() {
    for platform in PLATFORMS {
        let detected = decoders(platform);
        for kind in capture_kinds() {
            let actual = render_capture(build_capture_leg_spec_with_probes(
                &kind,
                &output_caps(platform),
                super::platform_plan::PlatformPlan::new(platform),
                true,
                &detected,
            ));
            assert_snapshot(&format!("{platform:?}-capture-{}", kind.tag()), &actual);
        }
    }
}

#[test]
fn assembly_freeze_missing_capture_decoders() {
    for platform in PLATFORMS {
        for kind in capture_kinds().into_iter().skip(2) {
            let actual = render_capture(build_capture_leg_spec_with_probes(
                &kind,
                &output_caps(platform),
                super::platform_plan::PlatformPlan::new(platform),
                true,
                &[],
            ));
            assert_snapshot(&format!("{platform:?}-missing-{}", kind.tag()), &actual);
        }
    }
}

fn render_plan(plan: &[ElementSpec]) -> String {
    let mut rendered = String::new();
    for element in plan {
        // Unnamed elements keep GStreamer's automatic names in the live builder.
        write!(
            rendered,
            "{} name={}",
            element.factory,
            element.name.as_deref().unwrap_or("<auto>")
        )
        .expect("format element");
        for (key, value) in &element.props {
            write!(rendered, " {key}={value}").expect("format property");
        }
        rendered.push('\n');
    }
    rendered
}

#[test]
fn assembly_freeze_synthetic_legs() {
    for platform in PLATFORMS {
        for pattern in ["smpte", "black"] {
            let plan = synthetic_leg_plan(
                &output_caps(platform),
                pattern,
                super::platform_plan::PlatformPlan::new(platform),
            );
            assert_snapshot(
                &format!("{platform:?}-synthetic-{pattern}"),
                &render_plan(&plan),
            );
        }
    }
}

#[test]
fn assembly_freeze_network_video_branches() {
    for platform in PLATFORMS {
        for kind in [
            InputKind::RtmpLocalhost,
            InputKind::SrtIngest {
                port: SRT_INGEST_DEFAULT_PORT,
            },
        ] {
            // Both network heads feed the same normalized video branch.
            let plan = network_video_branch_plan(
                &output_caps(platform),
                super::platform_plan::PlatformPlan::new(platform),
            );
            assert_snapshot(
                &format!("{platform:?}-network-{}", kind.tag()),
                &render_plan(&plan),
            );
        }
    }
}
