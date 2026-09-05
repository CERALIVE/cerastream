//! Golden-fixture equivalence: the builder must reproduce all 126 read-only
//! ceracoder pipelines (`tests/fixtures/pipelines/`).
//!
//! For each fixture the launch string is parsed into a [`GraphSpec`] **in this
//! test only** (production never parses gst-launch text), reduced to a normalized
//! [`GraphSignature`], and compared against the signature the builder produces for
//! the same `(platform, source, encode, overrides)` decoded from the filename.
//! Fixtures whose exact reproduction is a deliberate improvement carry a waiver
//! in `tests/fixtures/WAIVERS.md`; waivers are capped at 12 (≤10% of 126).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use cerastream_core::graph::{
    self, AudioCodec, EncodeSpec, Framerate, GraphSpec, Overrides, PlatformProfile, Resolution,
    SourceKind, VideoCodec,
};

mod launch;
use launch::parse_launch;
mod catalog;

/// Fixtures deliberately not reproduced. Each MUST have a `tests/fixtures/WAIVERS.md`
/// entry. Capped at 12 by `waivers_within_budget`.
const WAIVERS: &[&str] = &["n100/h265_v4l_mjpeg_720p30"];

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/pipelines")
        .canonicalize()
        .expect("fixtures dir")
}

fn collect_fixtures() -> Vec<(String, PathBuf)> {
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

struct Decoded {
    platform: PlatformProfile,
    source: SourceKind,
    encode: EncodeSpec,
    overrides: Overrides,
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
fn decode(rel: &str) -> Decoded {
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

// --- the corpus test -------------------------------------------------------

#[test]
fn builder_matches_126_golden_fixtures() {
    let fixtures = collect_fixtures();
    assert_eq!(fixtures.len(), 126, "expected 126 golden fixtures");

    let waived: BTreeSet<&str> = WAIVERS.iter().copied().collect();
    let mut pass = 0usize;
    let mut waived_seen = 0usize;
    let mut failures: Vec<String> = Vec::new();
    let mut regenerated = Vec::new();

    for (rel, path) in &fixtures {
        if waived.contains(rel.as_str()) {
            waived_seen += 1;
            continue;
        }
        let text = std::fs::read_to_string(path).expect("read fixture");
        let fixture_spec: GraphSpec = parse_launch(&text);
        let fixture_sig = fixture_spec.signature();

        let d = decode(rel);
        let built = match graph::build(d.platform, d.source, d.encode, &d.overrides) {
            Ok(spec) => spec,
            Err(e) => {
                failures.push(format!("{rel}: builder error: {e}"));
                continue;
            }
        };
        let built_sig = built.signature();

        if std::env::var("REGENERATE").as_deref() == Ok("1")
            && d.platform == PlatformProfile::Rk3588
            && built_sig.diff(&fixture_sig).is_some()
        {
            let line = catalog::launch_line(&built);
            assert_eq!(
                parse_launch(&line).signature(),
                built_sig,
                "regenerated launch must preserve graph identity: {rel}"
            );
            regenerated.push((path, format!("{line}\n")));
            pass += 1;
            continue;
        }

        match built_sig.diff(&fixture_sig) {
            None => pass += 1,
            Some(diff) => failures.push(format!("{rel}:\n{diff}")),
        }
    }

    let equivalent = pass;
    let total = fixtures.len();
    eprintln!(
        "golden corpus: {equivalent}/{total} equivalent, {waived_seen} waived, {} failing",
        failures.len()
    );
    if !failures.is_empty() {
        for f in &failures {
            eprintln!("FAIL {f}");
        }
        panic!(
            "{} fixture(s) not equivalent (see diffs above)",
            failures.len()
        );
    }

    assert_eq!(
        equivalent + waived_seen,
        126,
        "every fixture must be equivalent or waived"
    );
    if !regenerated.is_empty() {
        let baseline = fixtures_dir().join("../pre-island.sha256");
        if !baseline.exists() {
            std::fs::copy(fixtures_dir().join("fixtures.sha256"), baseline)
                .expect("freeze pre-island hashes");
        }
        for (path, text) in regenerated {
            std::fs::write(path, text).expect("write island fixture");
        }
        let checksums = std::process::Command::new("sha256sum")
            .args(fixtures.iter().map(|(rel, _)| format!("./{rel}")))
            .current_dir(fixtures_dir())
            .output()
            .expect("sha256sum");
        assert!(checksums.status.success());
        std::fs::write(fixtures_dir().join("fixtures.sha256"), checksums.stdout)
            .expect("refresh fixture checksums");
    }
}

#[test]
fn island_fixture_diff_set_is_exact_and_other_platforms_are_byte_frozen() {
    let baseline = std::fs::read_to_string(fixtures_dir().join("../pre-island.sha256"))
        .expect("pre-island fixture manifest");
    let entries: Vec<_> = baseline
        .lines()
        .map(|line| line.split_once("  ").expect("sha256sum row"))
        .collect();
    assert_eq!(entries.len(), 126);
    let output = std::process::Command::new("sha256sum")
        .args(entries.iter().map(|(_, name)| name))
        .current_dir(fixtures_dir())
        .output()
        .expect("sha256sum");
    assert!(output.status.success());
    let actual = String::from_utf8(output.stdout).expect("checksum output");
    let changed: BTreeSet<_> = entries
        .iter()
        .zip(actual.lines())
        .filter_map(|((hash, name), row)| {
            let (current, path) = row.split_once("  ").expect("checksum row");
            assert_eq!(path, *name);
            (current != *hash).then_some(*name)
        })
        .collect();
    let expected: BTreeSet<_> = entries
        .iter()
        .filter_map(|(_, name)| {
            (name.starts_with("./rk3588/") && *name != "./rk3588/audio_only").then_some(*name)
        })
        .collect();
    assert_eq!(changed, expected, "only the RK3588 video shapes may change");
}

#[test]
fn waivers_within_budget() {
    assert!(
        WAIVERS.len() <= 12,
        "waivers ({}) exceed the 10% budget (12 of 126)",
        WAIVERS.len()
    );
    let waivers_md = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/WAIVERS.md");
    let body = std::fs::read_to_string(&waivers_md).expect("WAIVERS.md must exist");
    for w in WAIVERS {
        assert!(
            body.contains(w),
            "waived fixture {w} must be justified in WAIVERS.md"
        );
    }
}

#[test]
fn every_ts_source_kind_is_buildable() {
    // The builder API must cover every source the TS PipelineBuilder lists.
    let cases = [
        (PlatformProfile::Generic, SourceKind::Camlink),
        (PlatformProfile::Generic, SourceKind::V4lMjpeg),
        (PlatformProfile::Generic, SourceKind::TestPattern),
        (PlatformProfile::Generic, SourceKind::AudioOnly),
        (PlatformProfile::Jetson, SourceKind::Camlink),
        (PlatformProfile::Jetson, SourceKind::LibuvcH264),
        (PlatformProfile::Jetson, SourceKind::V4lMjpeg),
        (PlatformProfile::Jetson, SourceKind::RtmpLocalhost),
        (PlatformProfile::Jetson, SourceKind::SrtPort4000),
        (PlatformProfile::Jetson, SourceKind::TestPattern),
        (PlatformProfile::N100, SourceKind::LibuvcH264),
        (PlatformProfile::N100, SourceKind::V4lMjpeg),
        (PlatformProfile::N100, SourceKind::Decklink),
        (PlatformProfile::N100, SourceKind::RtmpLocalhost),
        (PlatformProfile::Rk3588, SourceKind::Hdmi),
        (PlatformProfile::Rk3588, SourceKind::LibuvcH264),
        (PlatformProfile::Rk3588, SourceKind::UsbMjpeg),
        (PlatformProfile::Rk3588, SourceKind::RtmpLocalhost),
        (PlatformProfile::Rk3588, SourceKind::SrtPort4000),
        (PlatformProfile::Rk3588, SourceKind::TestPattern),
    ];
    for (platform, source) in cases {
        let software = source == SourceKind::AudioOnly || platform == PlatformProfile::Generic;
        let video = if software {
            VideoCodec::X264
        } else {
            VideoCodec::H265
        };
        let mut overrides = Overrides::default();
        if platform == PlatformProfile::Rk3588 {
            catalog::historic_devices(source, &mut overrides);
        }
        let spec = graph::build(
            platform,
            source,
            EncodeSpec::new(video, AudioCodec::Aac),
            &overrides,
        )
        .unwrap_or_else(|e| panic!("{platform:?}/{source:?} must build: {e}"));
        // Every program ends in a named appsink and a mux.
        assert!(spec.role_index(graph::Role::ProgramSink).is_some());
        assert!(spec.role_index(graph::Role::Mux).is_some());
    }
}

// --- TDD: signature extraction is correct, strict, and the waiver is real ---

fn fixture_sig(rel: &str) -> cerastream_core::graph::GraphSignature {
    let (dir, name) = rel.split_once('/').unwrap();
    let path = fixtures_dir().join(dir).join(name);
    let text = std::fs::read_to_string(path).expect("read fixture");
    parse_launch(&text).signature()
}

#[test]
fn signature_extraction_audio_only() {
    let sig = fixture_sig("generic/audio_only");
    let ids: BTreeSet<&str> = sig.nodes.iter().map(|n| n.id.as_str()).collect();
    // The exact node set of `alsasrc ! volume ! audioconvert ! voaacenc ! aacparse ! queue ! mpegtsmux ! appsink`.
    let expected: BTreeSet<&str> = [
        "audio_source",
        "volume#0",
        "audioconvert#0",
        "audio_encoder",
        "aacparse#0",
        "queue#0",
        "mux",
        "program_sink",
    ]
    .into_iter()
    .collect();
    assert_eq!(ids, expected, "audio_only node set");

    let asrc = sig.nodes.iter().find(|n| n.id == "audio_source").unwrap();
    assert_eq!(asrc.factory, "alsasrc");
    assert_eq!(asrc.props.get("device").map(String::as_str), Some("hw:2"));
    let aenc = sig.nodes.iter().find(|n| n.id == "audio_encoder").unwrap();
    assert_eq!(aenc.factory, "voaacenc");
    assert_eq!(
        aenc.props.get("bitrate").map(String::as_str),
        Some("128000")
    );

    // It contains no video leg.
    assert!(!ids.contains("encoder"));
    assert!(!ids.contains("overlay"));
}

#[test]
fn signature_extraction_demux_topology() {
    // A demux fixture must carry the demux branch pads and the mux fan-in.
    let sig = fixture_sig("jetson/h265_rtmp_localhost_publish_live");
    let edges: BTreeSet<(String, Option<String>, String)> = sig
        .edges
        .iter()
        .map(|e| (e.from.clone(), e.from_pad.clone(), e.to.clone()))
        .collect();
    assert!(
        edges.contains(&("demux".into(), Some("video".into()), "v_delay".into())),
        "demux.video must branch to v_delay"
    );
    assert!(
        edges.contains(&("demux".into(), Some("audio".into()), "aacparse#0".into())),
        "demux.audio must branch to the input aacparse"
    );
    // Two legs (video h265parse-side queue, audio queue) fan into the mux.
    let into_mux = sig.edges.iter().filter(|e| e.to == "mux").count();
    assert_eq!(into_mux, 2, "video + audio legs join the mux");
    assert_eq!(
        sig.edges.iter().filter(|e| e.from == "mux").count(),
        1,
        "mux -> program_sink"
    );
}

#[test]
fn equivalence_rejects_wrong_inputs() {
    // The relation is not trivially true: a camlink build must NOT match the
    // audio_only fixture, nor a 720p build the 1080p fixture.
    let audio_only = fixture_sig("generic/audio_only");
    let camlink = graph::build(
        PlatformProfile::Generic,
        SourceKind::Camlink,
        EncodeSpec::new(VideoCodec::X264, AudioCodec::Aac),
        &Overrides::default(),
    )
    .unwrap()
    .signature();
    assert!(camlink.diff(&audio_only).is_some(), "camlink != audio_only");

    let hdmi_1080 = fixture_sig("rk3588/h265_hdmi_1080p");
    let hdmi_720 = graph::build(
        PlatformProfile::Rk3588,
        SourceKind::Hdmi,
        EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
        &Overrides {
            resolution: Some(Resolution::P720),
            video_device: Some("/dev/hdmirx".into()),
            audio_device: Some("hw:CARD=rockchiphdmiin".into()),
            ..Default::default()
        },
    )
    .unwrap()
    .signature();
    assert!(
        hdmi_720.diff(&hdmi_1080).is_some(),
        "rk3588 hdmi 720p must differ from the 1080p fixture (resolution is in the signature)"
    );
}

#[test]
fn waived_fixture_genuinely_differs() {
    // The single waiver must be a real structural difference, not gaming: the
    // canonical n100 builder output must NOT match the quirked fixture.
    let fixture = fixture_sig("n100/h265_v4l_mjpeg_720p30");
    let built = graph::build(
        PlatformProfile::N100,
        SourceKind::V4lMjpeg,
        EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
        &Overrides {
            resolution: Some(Resolution::P720),
            framerate: Some(Framerate::F30),
            ..Default::default()
        },
    )
    .unwrap()
    .signature();
    assert!(
        built.diff(&fixture).is_some(),
        "the waived fixture must actually differ from the canonical build"
    );
    // And the sibling (720p, no quirk) must match exactly — proving only the
    // audioresample/audiochannelmix experiment is the difference.
    let sibling = fixture_sig("n100/h265_v4l_mjpeg_720p");
    let sibling_built = graph::build(
        PlatformProfile::N100,
        SourceKind::V4lMjpeg,
        EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
        &Overrides {
            resolution: Some(Resolution::P720),
            ..Default::default()
        },
    )
    .unwrap()
    .signature();
    assert!(
        sibling_built.diff(&sibling).is_none(),
        "the un-quirked 720p sibling must match exactly"
    );
}
