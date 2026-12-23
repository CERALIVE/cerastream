//! Compare all declared fields and the ordered links, including the paths
//! that are not present on the host running the assembly snapshot tests.
use super::*;
use crate::engine::assembly_freeze_tests::{capture_kinds, decoders};

pub(super) fn linear(actual: &GraphSpec, elements: Vec<ElementSpec>) {
    let mut expected = GraphSpec {
        elements,
        links: Vec::new(),
    };
    for i in 1..expected.elements.len() {
        expected.link(i - 1, i);
    }
    assert_eq!(*actual, expected);
}

pub(super) fn program(plan: PlatformPlan, caps: &str, scale: &ElementSpec) {
    let detected = decoders(plan.kind);
    for kind in capture_kinds() {
        let path = format!(
            "{}/tests/fixtures/assembly-freeze/{:?}-capture-{}.pipeline",
            env!("CARGO_MANIFEST_DIR"),
            plan.kind,
            kind.tag()
        );
        let mut frozen = std::fs::read_to_string(path).unwrap();
        if scale.prop_value("fit") == Some("true") {
            frozen = frozen
                .replace(" rgaconvert\n", " rgaconvert fit=true\n")
                .replace(
                    "format=NV12,width=",
                    "format=NV12,pixel-aspect-ratio=1/1,width=",
                );
        }
        let graph = build_capture_leg_spec_with_probes(&kind, caps, plan, true, &detected).unwrap();
        assert_eq!(graph::render_launch_string(&graph), frozen);
    }
    let mut chain = Vec::new();
    if scale.factory == "videoscale" {
        chain.push(ElementSpec::new("videoconvert"));
    }
    chain.push(scale.clone());
    let rate = ElementSpec::new("videorate");
    let filter = ElementSpec::caps(caps);
    let queue = ElementSpec::new("queue");
    for pattern in ["black", "smpte"] {
        let mut expected = vec![ElementSpec::new("videotestsrc")
            .prop("is-live", "true")
            .prop("pattern", pattern)];
        expected.extend_from_slice(&chain);
        expected.extend([rate.clone(), filter.clone(), queue.clone()]);
        assert_eq!(synthetic_leg_plan(caps, pattern, plan), expected);
    }
    chain.extend([
        rate.prop("skip-to-first", "true")
            .prop("max-duplication-time", "1500000000"),
        filter,
        queue,
    ]);
    assert_eq!(network_video_branch_plan(caps, plan), chain);
}

fn encoder(software: bool) -> ElementSpec {
    if software {
        ElementSpec::new("x264enc")
            .prop("speed-preset", "ultrafast")
            .prop("tune", "zerolatency")
            .prop("key-int-max", "15")
            .prop("bitrate", "1500")
    } else {
        ElementSpec::new("mpph264enc")
    }
}

const ANNEX_B: &str = "video/x-h264,stream-format=byte-stream,alignment=au";

#[test]
fn compressed_idle_camera_decodes_before_scaling() {
    let source = SourceSpec::build(InputKind::Mjpeg {
        device: Some("/dev/video1".into()),
        resolution: None,
        framerate: None,
    });
    let idle = build_idle_preview_spec(&source, Some("jpegdec"), &IdlePreviewSpec::default());
    let mut expected = idle_elements(
        &ElementSpec::new("videoscale").prop("add-borders", "true"),
        "video/x-raw,width=640,height=360,pixel-aspect-ratio=1/1",
    );
    expected.splice(
        1..1,
        [
            ElementSpec::caps("image/jpeg"),
            ElementSpec::new("jpegparse"),
            ElementSpec::new("jpegdec"),
        ],
    );
    linear(&idle, expected);
}

pub(super) fn idle_preview(actual: &GraphSpec, scale: &ElementSpec, caps: &str) {
    linear(actual, idle_elements(scale, caps));
}

fn idle_elements(scale: &ElementSpec, caps: &str) -> Vec<ElementSpec> {
    let source = ElementSpec::new("v4l2src")
        .with_role(Role::VideoSource)
        .prop("device", "/dev/video1");
    let software = scale.factory == "videoscale";
    let mut elements = if software {
        vec![source, ElementSpec::new("videoconvert")]
    } else {
        vec![source.prop("io-mode", "dmabuf")]
    };
    elements.extend([
        scale.clone(),
        ElementSpec::new("videorate"),
        ElementSpec::caps(caps),
        ElementSpec::new("queue"),
        encoder(software),
        ElementSpec::new("h264parse").prop("config-interval", "-1"),
        ElementSpec::caps(ANNEX_B),
        ElementSpec::new("appsink")
            .named("appsink", Role::ProgramSink)
            .prop("sync", "false")
            .prop("max-buffers", "8")
            .prop("drop", "true"),
    ]);
    elements
}

pub(super) fn live_preview(actual: &GraphSpec, scale: &ElementSpec, caps: &str) {
    let software = scale.factory == "videoscale";
    let mut expected = GraphSpec::new();
    expected.elements = vec![
        ElementSpec::new("videotestsrc"),
        ElementSpec::new("x264enc").with_role(Role::Encoder),
        ElementSpec::new("tee")
            .with_name("preview_tee")
            .prop("allow-not-linked", "true"),
        ElementSpec::new("valve")
            .with_name("preview_valve")
            .prop("drop", "true"),
        ElementSpec::new("queue")
            .with_name("preview_q")
            .prop("leaky", "downstream")
            .prop("max-size-buffers", "4")
            .prop("max-size-bytes", "0")
            .prop("max-size-time", "0")
            .prop("silent", "true"),
        scale.clone().with_name("preview_scale"),
        ElementSpec::caps(caps).with_name("preview_caps"),
        encoder(software).with_name("preview_enc"),
    ];
    expected.link(0, 2);
    expected.link(2, 1);
    for i in 2..6 {
        expected.link(i, i + 1);
    }
    if software {
        expected.push(ElementSpec::new("videoconvert").with_name("preview_convert"));
        expected.link(6, 8);
        expected.link(8, 7);
    } else {
        expected.link(6, 7);
    }
    let parse = expected.push(
        ElementSpec::new("h264parse")
            .with_name("preview_parse")
            .prop("config-interval", "-1"),
    );
    expected.push(ElementSpec::caps(ANNEX_B).with_name("preview_annexb"));
    expected.push(
        ElementSpec::new("appsink")
            .with_name("preview_sink")
            .prop("async", "false")
            .prop("sync", "false")
            .prop("max-buffers", "8")
            .prop("drop", "true"),
    );
    expected.link(7, parse);
    expected.link(parse, parse + 1);
    expected.link(parse + 1, parse + 2);
    assert_eq!(*actual, expected);
}

#[test]
fn preview_rejects_a_missing_or_unlinked_program_encoder_without_editing_the_graph() {
    for elements in [
        vec![],
        vec![ElementSpec::new("x264enc").with_role(Role::Encoder)],
    ] {
        let mut graph = GraphSpec {
            elements,
            links: vec![],
        };
        let original = graph.clone();
        assert!(matches!(
            splice_preview(&mut graph, &PreviewLegSpec::default()),
            Err(graph::GraphError::Unsupported(_))
        ));
        assert_eq!(graph, original);
    }
}

#[test]
fn capture_retains_the_selected_tap_and_declared_converter_properties() {
    let norm = graph::LegNormalization {
        converter: "videoconvert",
        converter_properties: &[("n-threads", "2"), ("qos", "true")],
        source_io_mode: None,
        out_caps: SQUARE,
    };
    let source = SourceSpec::build(InputKind::RtmpLocalhost);
    let mut expected = GraphSpec {
        elements: vec![
            ElementSpec::new("rtmpsrc")
                .with_role(Role::VideoSource)
                .prop("location", "rtmp://127.0.0.1/publish/live"),
            ElementSpec::new("flvdemux").named("demux", Role::Demux),
            ElementSpec::new("videoconvert")
                .prop("n-threads", "2")
                .prop("qos", "true"),
            ElementSpec::new("videoscale").prop("add-borders", "true"),
            ElementSpec::new("videorate"),
            ElementSpec::caps(SQUARE),
            ElementSpec::new("queue"),
        ],
        links: vec![],
    };
    expected.link(0, 1);
    expected.link_pad(1, Some("video"), 2, None);
    for i in 2..6 {
        expected.link(i, i + 1);
    }
    assert_eq!(graph::build_capture_leg(&source, None, &norm), expected);
    let mut untapped = SourceSpec::build(camera());
    untapped.video = None;
    let mut elements = vec![ElementSpec::new("v4l2src")
        .with_role(Role::VideoSource)
        .prop("device", "/dev/video1")];
    elements.extend_from_slice(&expected.elements[2..]);
    linear(&graph::build_capture_leg(&untapped, None, &norm), elements);
}

#[test]
fn live_splice_keeps_the_audio_branch_and_non_native_program_tap() {
    let mut actual = GraphSpec::new();
    let video = actual.push(ElementSpec::new("videotestsrc"));
    let audio = actual.push(ElementSpec::new("audiotestsrc"));
    let venc = actual.push(ElementSpec::new("mpph264enc").with_role(Role::Encoder));
    let aenc = actual.push(ElementSpec::new("opusenc").with_role(Role::AudioEncoder));
    actual.link(audio, aenc);
    actual.link(video, venc);
    let mut expected = GraphSpec {
        elements: actual.elements.clone(),
        links: vec![],
    };
    splice_preview(
        &mut actual,
        &PreviewLegSpec {
            idle: false,
            ..Default::default()
        },
    )
    .unwrap();
    let queue = |name| {
        ElementSpec::new("queue")
            .with_name(name)
            .prop("leaky", "downstream")
            .prop("max-size-buffers", "4")
            .prop("max-size-bytes", "0")
            .prop("max-size-time", "0")
            .prop("silent", "true")
    };
    expected.elements.extend([
        ElementSpec::new("tee")
            .with_name("preview_tee")
            .prop("allow-not-linked", "true"),
        ElementSpec::new("videoconvert").with_name("program_mpp_convert"),
        ElementSpec::caps("video/x-raw,format=NV12").with_name("program_mpp_caps"),
        ElementSpec::new("valve")
            .with_name("preview_valve")
            .prop("drop", "false"),
        queue("preview_q"),
        ElementSpec::new("videoscale")
            .with_name("preview_scale")
            .prop("add-borders", "true"),
        ElementSpec::caps("video/x-raw,width=640,height=360,pixel-aspect-ratio=1/1")
            .with_name("preview_caps"),
        encoder(true).with_name("preview_enc"),
        ElementSpec::new("videoconvert").with_name("preview_convert"),
        ElementSpec::new("h264parse")
            .with_name("preview_parse")
            .prop("config-interval", "-1"),
        ElementSpec::caps(ANNEX_B).with_name("preview_annexb"),
        ElementSpec::new("appsink")
            .with_name("preview_sink")
            .prop("async", "false")
            .prop("sync", "false")
            .prop("max-buffers", "8")
            .prop("drop", "true"),
        ElementSpec::new("tee")
            .with_name("preview_audio_tee")
            .prop("allow-not-linked", "true"),
        queue("preview_audio_q"),
        ElementSpec::new("level")
            .with_name("preview_level")
            .prop("post-messages", "true")
            .prop("interval", "100000000"),
        ElementSpec::new("fakesink")
            .with_name("preview_audio_sink")
            .prop("sync", "false")
            .prop("async", "false"),
    ]);
    for (from, to) in [
        (1, 16),
        (0, 4),
        (4, 5),
        (5, 6),
        (6, 2),
        (4, 7),
        (7, 8),
        (8, 9),
        (9, 10),
        (10, 12),
        (12, 11),
        (11, 13),
        (13, 14),
        (14, 15),
        (16, 3),
        (16, 17),
        (17, 18),
        (18, 19),
    ] {
        expected.link(from, to);
    }
    assert_eq!(actual, expected);
}
