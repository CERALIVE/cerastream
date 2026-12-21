use super::capture::build_capture_leg_spec_with_probes;
use super::encode::{leg_output_caps, make_from_spec};
use super::network::network_video_branch_plan;
use super::pipeline::synthetic_leg_plan;
use super::platform_plan::PlatformPlan;
use cerastream_core::graph::{self, ElementSpec, GraphSpec, Overrides, Resolution, Role};
use cerastream_core::preview::{
    build_idle_preview_spec, splice_preview, IdlePreviewSpec, PreviewEncode, PreviewLegSpec,
};
use cerastream_core::sources::{InputKind, SourceSpec};
use cerastream_hal::HardwareKind;
use gstreamer::{self as gst, prelude::*};

#[path = "picture_shape_rga.rs"]
pub(super) mod rga;

#[path = "picture_shape_switch.rs"]
mod switching;

#[path = "picture_shape_graphs.rs"]
mod graphs;

const OLD: &str = "video/x-raw,format=I420,width=1920,height=1080,framerate=30/1";
const SQUARE: &str =
    "video/x-raw,format=I420,pixel-aspect-ratio=1/1,width=1920,height=1080,framerate=30/1";

fn output() -> Overrides {
    Overrides {
        resolution: Some(Resolution::P1080),
        ..Default::default()
    }
}

fn camera() -> InputKind {
    InputKind::Camlink {
        device: Some("/dev/video1".into()),
    }
}

// Replace only the device with a deterministic test card. The reference is the
// original software ladder, including its unconstrained output pixel aspect.
fn pixels(input: &str, pattern: &str, reference: bool) -> (gst::Caps, Vec<u8>) {
    pixels_at(input, pattern, reference, (1920, 1080))
}

fn pixels_at(
    input: &str,
    pattern: &str,
    reference: bool,
    size: (u32, u32),
) -> (gst::Caps, Vec<u8>) {
    gst::init().unwrap();
    let pipeline = gst::parse::launch(&format!(
        "videotestsrc num-buffers=3 pattern={pattern} ! video/x-raw,format=I420,{input},framerate=30/1 ! identity name=head"
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let mut head = pipeline.by_name("head").unwrap();
    let plan = PlatformPlan::new(HardwareKind::Generic);
    let chain = if reference {
        vec![
            ElementSpec::new("videoconvert"),
            ElementSpec::new("videoscale"),
            ElementSpec::new("videorate"),
            ElementSpec::caps(OLD),
            ElementSpec::new("queue"),
        ]
    } else {
        let mut geometry = super::encode::OutputGeometry::from(&output());
        geometry.size = size;
        let caps = leg_output_caps(geometry, plan.kind);
        let leg = build_capture_leg_spec_with_probes(&camera(), &caps, plan, true, &[]).unwrap();
        leg.elements.into_iter().skip(1).collect()
    };
    for spec in chain {
        let element = make_from_spec(&spec).unwrap();
        graph::apply_properties(&element, &spec).unwrap();
        pipeline.add(&element).unwrap();
        head.link(&element).unwrap();
        head = element;
    }
    let sink = gstreamer_app::AppSink::builder().sync(false).build();
    pipeline.add(&sink).unwrap();
    head.link(&sink).unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    let sample = sink.try_pull_sample(gst::ClockTime::from_seconds(5));
    pipeline.set_state(gst::State::Null).unwrap();
    let sample = sample.expect("software leg delivered a picture");
    let frame = sample.buffer().unwrap().map_readable().unwrap();
    (sample.caps().unwrap().to_owned(), frame.to_vec())
}

#[test]
fn software_preserves_display_shape_and_full_frame_bytes() {
    for (input, left, right) in [
        ("width=1440,height=1080,pixel-aspect-ratio=1/1", 240, 240),
        ("width=1080,height=1920,pixel-aspect-ratio=1/1", 656, 657),
        ("width=1440,height=1080,pixel-aspect-ratio=4/3", 0, 0),
        ("width=1920,height=1080,pixel-aspect-ratio=1/1", 0, 0),
    ] {
        let (caps, frame) = pixels(input, "white", false);
        let row = &frame[540 * 1920..541 * 1920];
        let bars = (
            row.iter().take_while(|&&y| y == 16).count(),
            row.iter().rev().take_while(|&&y| y == 16).count(),
        );
        assert_eq!(bars, (left, right), "{input}");
        assert!(row[left..1920 - right].iter().all(|&y| y == 235));
        let negotiated = format!("{SQUARE},multiview-mode=mono,interlace-mode=progressive")
            .parse::<gst::Caps>()
            .unwrap();
        assert_eq!(caps, negotiated);
        if left == 0 {
            let (new_caps, new) = pixels(input, "checkers-8", false);
            let (old_caps, old) = pixels(input, "checkers-8", true);
            assert_eq!(new_caps, negotiated);
            assert_eq!(old_caps, negotiated);
            assert!(new == old, "{input}");
        }
    }
}

fn check_previews(encode: PreviewEncode, scale: ElementSpec, caps: &str) {
    let source = SourceSpec::build(camera());
    let idle = build_idle_preview_spec(
        &source,
        None,
        &IdlePreviewSpec {
            encode: encode.clone(),
            ..Default::default()
        },
    );
    let index = idle
        .elements
        .iter()
        .position(|e| e.factory == scale.factory)
        .unwrap();
    assert_eq!(idle.elements[index], scale);
    assert_eq!(idle.elements[index + 2], ElementSpec::caps(caps));
    graphs::idle_preview(&idle, &scale, caps);
    let mut live = GraphSpec::new();
    let src = live.push(ElementSpec::new("videotestsrc"));
    let enc = live.push(ElementSpec::new("x264enc").with_role(Role::Encoder));
    live.link(src, enc);
    splice_preview(
        &mut live,
        &PreviewLegSpec {
            encode,
            scaler: if scale.factory == "videoscale" {
                "videoscale"
            } else {
                "rgaconvert"
            },
            ..Default::default()
        },
    )
    .unwrap();
    let named = |name: &str| {
        live.elements
            .iter()
            .find(|e| e.name.as_deref() == Some(name))
            .unwrap()
    };
    graphs::live_preview(&live, &scale, caps);
    assert_eq!(*named("preview_scale"), scale.with_name("preview_scale"));
    assert_eq!(
        *named("preview_caps"),
        ElementSpec::caps(caps).with_name("preview_caps")
    );
}

#[test]
fn portable_legs_and_previews_request_square_pixels_and_borders() {
    let scale = ElementSpec::new("videoscale").prop("add-borders", "true");
    for platform in [
        HardwareKind::Generic,
        HardwareKind::Jetson,
        HardwareKind::N100,
    ] {
        let plan = PlatformPlan::new(platform);
        let caps = leg_output_caps(&output(), platform);
        assert_eq!(caps, SQUARE);
        graphs::program(plan, SQUARE, &scale);
        let camera = build_capture_leg_spec_with_probes(&camera(), &caps, plan, true, &[]).unwrap();
        for chain in [
            camera.elements,
            network_video_branch_plan(&caps, plan),
            synthetic_leg_plan(&caps, "black", plan),
            synthetic_leg_plan(&caps, "smpte", plan),
        ] {
            assert_eq!(chain[chain.len() - 4], scale);
            assert_eq!(chain[chain.len() - 2], ElementSpec::caps(SQUARE));
        }
    }
    check_previews(
        PreviewEncode::default(),
        scale,
        "video/x-raw,width=640,height=360,pixel-aspect-ratio=1/1",
    );
    gst::init().unwrap();
    let switch = cerastream_core::switching::SwitchGraph::builder(SQUARE)
        .add_test_pattern("camera", "white")
        .unwrap()
        .build()
        .unwrap();
    let scales: Vec<_> = switch
        .pipeline()
        .iterate_recurse()
        .into_iter()
        .map(Result::unwrap)
        .filter(|e| e.factory().is_some_and(|f| f.name() == "videoscale"))
        .map(|e| e.property::<bool>("add-borders"))
        .collect();
    assert_eq!(scales, [true]);
}

#[test]
fn landscape_gets_black_above_and_below_in_vertical_output() {
    let (caps, frame) = pixels_at(
        "width=1920,height=1080,pixel-aspect-ratio=1/1",
        "white",
        false,
        (1080, 1920),
    );
    let expected="video/x-raw,format=I420,pixel-aspect-ratio=1/1,width=1080,height=1920,framerate=30/1,multiview-mode=mono,interlace-mode=progressive".parse::<gst::Caps>().unwrap();
    assert_eq!(caps, expected);
    let column: Vec<_> = frame[..1080 * 1920]
        .as_chunks::<1080>()
        .0
        .iter()
        .map(|row| row[540])
        .collect();
    assert_eq!(column.iter().take_while(|&&y| y == 16).count(), 656);
    assert_eq!(column.iter().rev().take_while(|&&y| y == 16).count(), 657);
    assert!(column[656..1263].iter().all(|&y| y == 235));
}
