//! `dump-pipeline` diagnostic: render the SELECTED launch string for a
//! `(platform, source, codec)` build WITHOUT starting a stream.
//!
//! This is the engine's pipeline-spec echo — the byte-stable
//! [`cerastream_core::graph::render_launch_string`] applied to the graph
//! `graph::build` selects, printed to stdout. It is the capture method the
//! `adding-a-platform.md` board byte-comparison uses to prove RK3588 device
//! defaults are unchanged across a selection-mechanism change (no SRT loopback,
//! no live pipeline, so it is immune to the environmental stream-start blocks).

use std::process::ExitCode;

use cerastream_core::graph::{
    self, AudioCodec, EncodeSpec, Overrides, PlatformProfile, SourceKind, VideoCodec,
};

fn parse_platform(s: &str) -> Result<PlatformProfile, String> {
    match s {
        "generic" => Ok(PlatformProfile::Generic),
        "jetson" => Ok(PlatformProfile::Jetson),
        "n100" => Ok(PlatformProfile::N100),
        "rk3588" => Ok(PlatformProfile::Rk3588),
        other => Err(format!("unknown platform '{other}'")),
    }
}

fn parse_source(s: &str) -> Result<SourceKind, String> {
    match s {
        "camlink" => Ok(SourceKind::Camlink),
        "hdmi" => Ok(SourceKind::Hdmi),
        "v4l_mjpeg" => Ok(SourceKind::V4lMjpeg),
        "usb_mjpeg" => Ok(SourceKind::UsbMjpeg),
        "libuvc_h264" => Ok(SourceKind::LibuvcH264),
        "libuvc_h265" => Ok(SourceKind::UvcH265),
        "rtmp_localhost" => Ok(SourceKind::RtmpLocalhost),
        "srt_port_4000" => Ok(SourceKind::SrtPort4000),
        "test_pattern" => Ok(SourceKind::TestPattern),
        "decklink" => Ok(SourceKind::Decklink),
        "audio_only" => Ok(SourceKind::AudioOnly),
        other => Err(format!("unknown source '{other}'")),
    }
}

fn parse_codec(s: &str) -> Result<VideoCodec, String> {
    match s {
        "x264" => Ok(VideoCodec::X264),
        "h264" => Ok(VideoCodec::H264),
        "h265" => Ok(VideoCodec::H265),
        other => Err(format!("unknown codec '{other}'")),
    }
}

/// Render `graph::build(platform, source, {codec, AAC}, defaults)` and print its
/// launch string. `probe: None` → the per-platform default device profile, so the
/// output is exactly the SELECTED string a live RK3588 build carries.
pub fn dump(platform: &str, source: &str, codec: &str) -> ExitCode {
    let platform = match parse_platform(platform) {
        Ok(p) => p,
        Err(e) => return fail(&e),
    };
    let source = match parse_source(source) {
        Ok(s) => s,
        Err(e) => return fail(&e),
    };
    let codec = match parse_codec(codec) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };

    match graph::build(
        platform,
        source,
        EncodeSpec::new(codec, AudioCodec::Aac),
        &Overrides::default(),
    ) {
        Ok(spec) => {
            print!("{}", graph::render_launch_string(&spec));
            ExitCode::SUCCESS
        }
        Err(e) => fail(&format!(
            "{platform:?}+{source:?}/{codec:?} does not build: {e}"
        )),
    }
}

fn fail(msg: &str) -> ExitCode {
    cerastream_core::jlog!(Error, "error: {msg}");
    ExitCode::FAILURE
}
