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
use std::path::Path;

use cerastream_core::graph::{
    self, AudioCodec, EncodeSpec, Framerate, GraphSpec, Overrides, PlatformProfile, Resolution,
    SourceKind, VideoCodec,
};

mod launch;
use launch::parse_launch;
mod catalog;
mod fixture_decode;
use fixture_decode::{collect_fixtures, decode, fixtures_dir};

/// Fixtures deliberately not reproduced. Each MUST have a `tests/fixtures/WAIVERS.md`
/// entry. Capped at 12 by `waivers_within_budget`.
const WAIVERS: &[&str] = &["n100/h265_v4l_mjpeg_720p30"];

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
