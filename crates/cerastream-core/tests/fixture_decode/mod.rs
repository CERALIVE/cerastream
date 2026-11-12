//! Shared decoding of the frozen golden fixture filenames into graph inputs.

use std::path::{Path, PathBuf};

use cerastream_core::graph::{
    AudioCodec, EncodeSpec, Framerate, Overrides, PlatformProfile, Resolution, SourceKind,
    VideoCodec,
};

use crate::catalog;

pub fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/pipelines")
        .canonicalize()
        .expect("fixtures dir")
}

pub fn collect_fixtures() -> Vec<(String, PathBuf)> {
    let root = fixtures_dir();
    let mut out = Vec::new();
    for platform in ["generic", "jetson", "n100", "rk3588"] {
        let dir = root.join(platform);
        for entry in std::fs::read_dir(&dir).expect("read platform dir") {
            let path = entry.expect("entry").path();
            if path.is_file() {
                let name = path.file_name().unwrap().to_string_lossy().to_string();
                out.push((format!("{platform}/{name}"), path));
            }
        }
    }
    out.sort();
    out
}

// --- filename → (platform, source, encode, overrides) ----------------------

pub struct Decoded {
    pub platform: PlatformProfile,
    pub source: SourceKind,
    pub encode: EncodeSpec,
    pub overrides: Overrides,
}

fn platform_of(dir: &str) -> PlatformProfile {
    match dir {
        "generic" => PlatformProfile::Generic,
        "jetson" => PlatformProfile::Jetson,
        "n100" => PlatformProfile::N100,
        "rk3588" => PlatformProfile::Rk3588,
        other => panic!("unknown platform dir {other}"),
    }
}

/// Decode one `platform/filename` into the builder inputs it represents.
pub fn decode(rel: &str) -> Decoded {
    let (dir, name) = rel.split_once('/').expect("platform/name");
    let platform = platform_of(dir);

    let (video, mut x264_preset, rest) = if let Some(r) = name.strip_prefix("x264_superfast_") {
        (VideoCodec::X264, Some(2), r)
    } else if let Some(r) = name.strip_prefix("x264_veryfast_") {
        (VideoCodec::X264, Some(3), r)
    } else if let Some(r) = name.strip_prefix("h265_") {
        (VideoCodec::H265, None, r)
    } else if name == "audio_only" {
        (VideoCodec::X264, None, name)
    } else {
        panic!("unknown codec prefix in {name}");
    };

    let (source, suffix) = match_source(rest);
    if video == VideoCodec::X264 && x264_preset.is_none() {
        x264_preset = Some(2);
    }

    let (resolution, framerate) = parse_res_fps(suffix);

    let mut overrides = Overrides {
        resolution,
        framerate,
        x264_speed_preset: if video == VideoCodec::X264 {
            x264_preset
        } else {
            None
        },
        ..Default::default()
    };
    if platform == PlatformProfile::Rk3588 {
        catalog::historic_devices(source, &mut overrides);
    }

    Decoded {
        platform,
        source,
        encode: EncodeSpec::new(video, AudioCodec::Aac),
        overrides,
    }
}

/// Strip the source name from the start of `rest`, returning the remaining
/// res/fps suffix (leading `_` removed).
fn match_source(rest: &str) -> (SourceKind, &str) {
    // Longest names first so `libuvc_h264` wins over `libuvch264`, etc.
    let table: &[(&str, SourceKind)] = &[
        ("audio_only", SourceKind::AudioOnly),
        ("rtmp_localhost_publish_live", SourceKind::RtmpLocalhost),
        ("srt_port_4000", SourceKind::SrtPort4000),
        ("test_pattern", SourceKind::TestPattern),
        ("libuvc_h264", SourceKind::LibuvcH264),
        ("libuvch264", SourceKind::LibuvcH264),
        ("usb_mjpeg", SourceKind::UsbMjpeg),
        ("v4l_mjpeg", SourceKind::V4lMjpeg),
        ("decklink", SourceKind::Decklink),
        ("camlink", SourceKind::Camlink),
        ("hdmi", SourceKind::Hdmi),
    ];
    for (key, kind) in table {
        if let Some(suffix) = rest.strip_prefix(key) {
            return (*kind, suffix.trim_start_matches('_'));
        }
    }
    panic!("unknown source in {rest}");
}

/// Parse a res/fps suffix: `1080p`, `1080p25`, `480p29.97`, `4k_2160p`,
/// `4k_2160p30`, `1080` (bare), `25fps`, `30fps`, or empty.
fn parse_res_fps(suffix: &str) -> (Option<Resolution>, Option<Framerate>) {
    if suffix.is_empty() {
        return (None, None);
    }
    if let Some(fps) = suffix.strip_suffix("fps") {
        return (None, parse_fps(fps));
    }
    if let Some(rest) = suffix.strip_prefix("4k_2160p") {
        return (Some(Resolution::P2160), parse_fps(rest));
    }
    // Leading digits = resolution; an optional `p` then the fps tail.
    let digits: String = suffix.chars().take_while(char::is_ascii_digit).collect();
    let res = match digits.as_str() {
        "480" => Some(Resolution::P480),
        "720" => Some(Resolution::P720),
        "1080" => Some(Resolution::P1080),
        "1440" => Some(Resolution::P1440),
        "2160" => Some(Resolution::P2160),
        _ => panic!("unknown resolution in {suffix}"),
    };
    let tail = suffix[digits.len()..].trim_start_matches('p');
    (res, parse_fps(tail))
}

fn parse_fps(s: &str) -> Option<Framerate> {
    match s {
        "" => None,
        "25" => Some(Framerate::F25),
        "29.97" => Some(Framerate::F2997),
        "30" => Some(Framerate::F30),
        "50" => Some(Framerate::F50),
        "60" => Some(Framerate::F60),
        other => panic!("unknown fps {other}"),
    }
}
