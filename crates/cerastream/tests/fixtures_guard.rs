//! Golden-fixture integrity guard.
//!
//! The 126 GStreamer pipeline files under `tests/fixtures/pipelines/` are
//! READ-ONLY copies of `ceracoder/pipeline/` (see that dir's `README.md` for the
//! origin SHA). They are the cross-encoder parity corpus: cerastream must produce
//! equivalent graphs for the same inputs, so the fixtures must never drift.
//!
//! This test fails if any fixture is added, removed, or mutated without
//! regenerating `fixtures.sha256` — making accidental edits a hard CI failure.
//! It shells out to `sha256sum -c` (coreutils, present on every Linux CI runner
//! and the device image) so the scaffold crates stay dependency-free.

use std::path::PathBuf;
use std::process::Command;

/// Repo-root-relative path to the fixtures dir. Climbs out of the crate but stays
/// inside the repo (allowed by docs/agents/anti-patterns.md Rule D — only paths *above* the repo root
/// are forbidden).
fn pipelines_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
        .join("pipelines")
}

#[test]
fn fixture_count_is_126() {
    let dir = pipelines_dir();
    let mut count = 0usize;
    for entry in walk(&dir) {
        let name = entry.file_name().unwrap().to_string_lossy().to_string();
        if name == "README.md" || name == "fixtures.sha256" {
            continue;
        }
        count += 1;
    }
    assert_eq!(
        count,
        126,
        "expected 126 golden pipeline fixtures, found {count} in {}",
        dir.display()
    );
}

#[test]
fn fixture_checksums_match_manifest() {
    let dir = pipelines_dir();
    let manifest = dir.join("fixtures.sha256");
    assert!(
        manifest.exists(),
        "missing checksum manifest at {}",
        manifest.display()
    );

    let output = Command::new("sha256sum")
        .arg("-c")
        .arg("fixtures.sha256")
        .current_dir(&dir)
        .output()
        .expect("failed to invoke sha256sum (coreutils required)");

    assert!(
        output.status.success(),
        "fixture checksum verification failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

/// Minimal recursive file walk (no external deps).
fn walk(root: &std::path::Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
        for entry in rd {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}
