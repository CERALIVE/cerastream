//! `probe-encoder`: the CHILD half of the hardware-encoder preflight.
//!
//! It builds the smallest graph that still reaches the real encoder's real
//! initialization — `videotestsrc → caps → <the encoder the session would use>
//! → fakesink` — runs it, and exits. The encoder element is lifted out of the
//! very graph [`cerastream_core::graph::build`] produces for this
//! `(platform, codec, resolution, framerate)`, so it carries the HAL's own
//! factory and property set rather than a second, driftable copy of them.
//!
//! The exit code IS the answer, and the parent
//! ([`crate::engine::encoder_probe`]) reads it as one: `0` the encoder survived,
//! non-zero it refused, killed-by-signal it took the process down. Nothing is
//! printed — a probe communicates by dying or not dying.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use cerastream_core::graph::{
    self, AudioCodec, ElementSpec, EncodeSpec, Framerate, GraphSpec, Overrides, PlatformProfile,
    RealizedGraph, Resolution, Role, SourceKind, VideoCodec,
};
use gstreamer as gst;
use gstreamer::prelude::*;

/// How long the child lets the encoder run before calling it survivable.
///
/// The failure this exists to catch is an init-time one (the driver rejects the
/// configuration and the vendor library then walks a bad index), so it lands
/// within the first frames or not at all. Kept well inside the parent's own
/// deadline so the parent reads an exit code rather than a timeout.
const RUN_WINDOW: Duration = Duration::from_millis(1500);

/// Frames asked for. Enough to be sure encoder init ran and produced output,
/// few enough that a healthy probe ends on EOS rather than the window.
const FRAMES: &str = "12";

pub fn probe(platform: &str, codec: &str, resolution: &str, framerate: &str) -> ExitCode {
    let Some(profile) = platform_profile(platform) else {
        return ExitCode::FAILURE;
    };
    let Some(video) = video_codec(codec) else {
        return ExitCode::FAILURE;
    };
    let Some(res) = parse_resolution(resolution)
        .map(Resolution::dims)
        .or_else(|| {
            let size = crate::engine::output_size::pixels(resolution)?;
            crate::engine::output_size::fits(platform.parse().ok()?, size).then_some(size)
        })
    else {
        return ExitCode::FAILURE;
    };
    let Some(fps) = parse_framerate(framerate) else {
        return ExitCode::FAILURE;
    };

    let Ok(spec) = encoder_probe_spec(profile, video, res, fps) else {
        return ExitCode::FAILURE;
    };
    if gst::init().is_err() {
        return ExitCode::FAILURE;
    }
    match run(&spec) {
        Ok(()) => ExitCode::SUCCESS,
        Err(()) => ExitCode::FAILURE,
    }
}

/// `videotestsrc → caps → <session encoder> → fakesink`, with the encoder taken
/// from the graph this platform/codec really builds.
fn encoder_probe_spec(
    profile: PlatformProfile,
    video: VideoCodec,
    res: (u32, u32),
    fps: Framerate,
) -> Result<GraphSpec, ()> {
    let mut base = graph::build(
        profile,
        SourceKind::TestPattern,
        EncodeSpec::new(video, AudioCodec::Aac),
        &Overrides {
            framerate: Some(fps),
            bitrate_overlay: Some(false),
            ..Default::default()
        },
    )
    .map_err(|_| ())?;
    crate::engine::output_size::configure_encoder(&mut base, res);
    let encoder = base
        .role_index(Role::Encoder)
        .map(|i| base.elements[i].clone())
        .ok_or(())?;

    let (w, h) = res;
    let mut spec = GraphSpec::new();
    let src = spec.push(ElementSpec::new("videotestsrc").prop("num-buffers", FRAMES));
    let caps = spec.push(ElementSpec::new("capsfilter").prop(
        "caps",
        format!(
            "video/x-raw,format=NV12,width={w},height={h},framerate={}",
            fps.fraction()
        ),
    ));
    let enc = spec.push(encoder);
    let sink = spec.push(ElementSpec::new("fakesink").prop("sync", "false"));
    spec.link(src, caps);
    spec.link(caps, enc);
    spec.link(enc, sink);
    Ok(spec)
}

/// PLAYING until EOS, an error, or the window. An error message is a REFUSAL
/// (non-zero exit); a crash never gets here at all, which is the whole point.
fn run(spec: &GraphSpec) -> Result<(), ()> {
    let realized = RealizedGraph::realize(spec).map_err(|_| ())?;
    let pipeline = realized.pipeline();
    if pipeline.set_state(gst::State::Playing).is_err() {
        let _ = pipeline.set_state(gst::State::Null);
        return Err(());
    }
    let outcome = watch(pipeline);
    let _ = pipeline.set_state(gst::State::Null);
    outcome
}

fn watch(pipeline: &gst::Pipeline) -> Result<(), ()> {
    let Some(bus) = pipeline.bus() else {
        return Err(());
    };
    let deadline = Instant::now() + RUN_WINDOW;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let Some(msg) = bus.timed_pop(gst::ClockTime::from_nseconds(
            u64::try_from(remaining.as_nanos()).unwrap_or(u64::MAX),
        )) else {
            break;
        };
        match msg.view() {
            gst::MessageView::Eos(_) => return Ok(()),
            gst::MessageView::Error(_) => return Err(()),
            _ => {}
        }
    }
    // The window closed with the encoder still alive and never complaining. That
    // is a survivable encoder — the fault being probed for is not survivable.
    Ok(())
}

fn platform_profile(s: &str) -> Option<PlatformProfile> {
    match s {
        "generic" => Some(PlatformProfile::Generic),
        "jetson" => Some(PlatformProfile::Jetson),
        "n100" => Some(PlatformProfile::N100),
        "rk3588" => Some(PlatformProfile::Rk3588),
        _ => None,
    }
}

fn video_codec(s: &str) -> Option<VideoCodec> {
    match s {
        "x264" => Some(VideoCodec::X264),
        "h264" => Some(VideoCodec::H264),
        "h265" => Some(VideoCodec::H265),
        _ => None,
    }
}

fn parse_resolution(wire: &str) -> Option<Resolution> {
    graph::config_mapping::resolution_from_wire(wire).ok()
}

fn parse_framerate(wire: &str) -> Option<Framerate> {
    let fps: f64 = wire.parse().ok()?;
    graph::config_mapping::framerate_from_wire(fps).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_probe_graph_carries_the_session_encoder_and_nothing_else_heavy() {
        // Given the rk3588 H.265 encode the operator asked for,
        // When the probe graph is built,
        // Then it is source → caps → THAT encoder → sink, with no mux, no audio
        // and no overlay — the probe must fail for the encoder's reasons only.
        let spec = encoder_probe_spec(
            PlatformProfile::Rk3588,
            VideoCodec::H265,
            Resolution::P2160.dims(),
            Framerate::F5994,
        )
        .expect("rk3588 h265 builds");
        let factories: Vec<&str> = spec.elements.iter().map(|e| e.factory.as_str()).collect();
        assert_eq!(
            factories,
            vec!["videotestsrc", "capsfilter", "mpph265enc", "fakesink"],
            "{factories:?}"
        );
    }

    #[test]
    fn the_probe_encoder_keeps_the_properties_the_session_would_apply() {
        // Given the encoder the session graph would build,
        // When it is lifted into the probe graph,
        // Then its properties come with it — probing a bare element would answer
        // for a configuration the session never uses.
        let spec = encoder_probe_spec(
            PlatformProfile::Rk3588,
            VideoCodec::H265,
            Resolution::P2160.dims(),
            Framerate::F5994,
        )
        .expect("rk3588 h265 builds");
        let encoder = spec
            .elements
            .iter()
            .find(|e| e.factory == "mpph265enc")
            .expect("encoder");
        assert!(
            encoder.prop_value("rc-mode").is_some(),
            "the pinned rate-control mode must ride the probe: {:?}",
            encoder.props
        );
    }

    #[test]
    fn the_probe_caps_are_the_requested_geometry() {
        // Given a 4K59.94 request,
        // When the probe graph is built,
        // Then the encoder is fed exactly that geometry — a probe at another size
        // would answer a question nobody asked.
        let spec = encoder_probe_spec(
            PlatformProfile::Rk3588,
            VideoCodec::H264,
            Resolution::P2160.dims(),
            Framerate::F5994,
        )
        .expect("rk3588 h264 builds");
        let caps = spec
            .elements
            .iter()
            .find(|e| e.factory == "capsfilter")
            .and_then(|e| e.prop_value("caps"))
            .expect("caps");
        assert!(caps.contains("width=3840"), "{caps}");
        assert!(caps.contains("height=2160"), "{caps}");
        assert!(caps.contains("framerate=60000/1001"), "{caps}");
    }

    #[test]
    fn an_unroutable_platform_or_codec_is_a_refusal_not_a_panic() {
        // Given arguments that name nothing,
        // When they are parsed,
        // Then the probe declines rather than unwrapping into a crash — a probe
        // that panics is indistinguishable from the crash it is looking for.
        assert!(platform_profile("nope").is_none());
        assert!(video_codec("nope").is_none());
        assert!(parse_resolution("1024x768").is_none());
        assert!(parse_framerate("not-a-number").is_none());
    }
}
