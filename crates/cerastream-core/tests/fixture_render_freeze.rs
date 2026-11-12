//! Byte-exact builder output for every golden fixture input, including unsupported
//! inputs. Generate the initial snapshots with UPDATE_FIXTURES=1.

use std::fs;
use std::path::Path;

use cerastream_core::graph;

pub mod catalog;
mod fixture_decode;

#[test]
fn every_golden_fixture_render_matches_frozen_bytes() {
    let fixtures = fixture_decode::collect_fixtures();
    assert_eq!(fixtures.len(), 126, "expected 126 golden fixture inputs");
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/render-freeze");
    let update = std::env::var("UPDATE_FIXTURES").as_deref() == Ok("1");
    if update {
        fs::create_dir_all(&directory).expect("create render-freeze directory");
    }

    for (rel, _) in fixtures {
        let d = fixture_decode::decode(&rel);
        let actual = match graph::build(d.platform, d.source, d.encode, &d.overrides) {
            Ok(graph) => graph::render_launch_string(&graph),
            Err(error) => format!("UNSUPPORTED: {error}"),
        };
        let path = directory.join(format!("{}.pipeline", rel.replace('/', "__")));
        if update {
            fs::write(&path, &actual).expect("write render-freeze snapshot");
        }
        let expected = fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!(
                "cannot read {}: {error}; generate with UPDATE_FIXTURES=1",
                path.display()
            )
        });
        if actual != expected {
            let offset = expected
                .bytes()
                .zip(actual.bytes())
                .position(|(e, a)| e != a)
                .unwrap_or(expected.len().min(actual.len()));
            let line = expected.as_bytes()[..offset]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count()
                + 1;
            panic!(
                "render-freeze snapshot mismatch for {} at line {line}:\n  - expected: {:?}\n  + actual:   {:?}",
                path.display(),
                expected.split_inclusive('\n').nth(line - 1),
                actual.split_inclusive('\n').nth(line - 1),
            );
        }
    }

    assert_eq!(
        fs::read_dir(&directory)
            .expect("read render-freeze directory")
            .count(),
        126,
        "expected 126 render-freeze snapshots"
    );
}
