//! Golden-fixture equivalence for the same-codec PASSTHROUGH graphs (Todo 16).
//!
//! Unlike `tests/fixtures/pipelines/` (the frozen 126-entry ceracoder corpus),
//! these fixtures live under `tests/fixtures/passthrough/` and are authored for
//! `graph::build_passthrough`: `source → h26xparse(config-interval=-1) → queue →
//! mpegtsmux → appsink`, NO decoder and NO encoder. Each fixture launch string is
//! parsed into a [`GraphSpec`] **in this test only** (production never parses
//! gst-launch text), reduced to a normalized signature, and compared against the
//! builder's output for the equivalent source.

use std::path::{Path, PathBuf};

use cerastream_core::graph::{self, Framerate, GraphSpec, Resolution};
use cerastream_core::sources::{InputKind, SourceSpec};

mod launch;
use launch::parse_launch;

fn fixture(name: &str) -> GraphSpec {
    let path: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/passthrough")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read passthrough fixture {}: {e}", path.display()));
    parse_launch(&text)
}

fn uvc_source(codec_h265: bool) -> SourceSpec {
    if codec_h265 {
        SourceSpec::build(InputKind::UvcH265 {
            index: Some("0".to_string()),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
        })
    } else {
        SourceSpec::build(InputKind::UvcH264 {
            index: Some("0".to_string()),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
            profile_high: false,
        })
    }
}

#[test]
fn h264_passthrough_matches_fixture() {
    let built = graph::build_passthrough(&uvc_source(false)).expect("h264 passthrough builds");
    let fixture = fixture("h264_passthrough_libuvch264");
    if let Some(diff) = built.signature().diff(&fixture.signature()) {
        panic!("h264 passthrough graph diverges from fixture:\n{diff}");
    }
}

#[test]
fn h265_passthrough_matches_fixture() {
    let built = graph::build_passthrough(&uvc_source(true)).expect("h265 passthrough builds");
    let fixture = fixture("h265_passthrough_libuvch264");
    if let Some(diff) = built.signature().diff(&fixture.signature()) {
        panic!("h265 passthrough graph diverges from fixture:\n{diff}");
    }
}

#[test]
fn passthrough_fixtures_carry_no_transcode_elements() {
    for name in ["h264_passthrough_libuvch264", "h265_passthrough_libuvch264"] {
        let g = fixture(name);
        let factories: Vec<&str> = g.elements.iter().map(|e| e.factory.as_str()).collect();
        assert!(
            !factories
                .iter()
                .any(|f| f.ends_with("enc") || f.ends_with("dec")),
            "{name}: a passthrough fixture must carry no encoder/decoder: {factories:?}"
        );
        assert!(factories.contains(&"mpegtsmux"), "{name}: muxes to MPEG-TS");
        assert!(
            factories.contains(&"appsink"),
            "{name}: ends in the program sink"
        );
    }
}
