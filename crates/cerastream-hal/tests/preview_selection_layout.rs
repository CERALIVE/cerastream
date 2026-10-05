//! Source-layout guard for the hardware-preview boundary.
//!
//! A runtime test can prove that resolution *works* from profile data
//! (`preview_encoder_boundary.rs`); it cannot prove that nothing ELSE also
//! decides. This one does the second half by reading the source: the generic
//! preview / config / IPC modules must never name a platform or a platform's
//! encoder factory in code. Selection happens at exactly one site — the HAL
//! lookup `cerastream_hal::preview_encoder_for` →
//! `PlatformProfile::preview_encoder` (`src/profiles/mod.rs`).
//!
//! Those three trees are the right scope precisely because they are
//! platform-agnostic by construction: `cerastream-core` and `cerastream-ipc` do
//! not even depend on `cerastream-hal` (the dependency points the other way).
//! The engine binary is deliberately NOT scanned — calling the HAL lookup with a
//! resolved `HardwareKind` is the sanctioned wiring, not a violation.
//!
//! Only in-repo paths are read (docs/agents/anti-patterns.md Rule D); comments are stripped before
//! matching, so a doc-comment reference to `HardwareKind` — which several of
//! these modules legitimately carry — is not a violation. String literals are
//! deliberately KEPT: a hardcoded `"mpph264enc"` is exactly what this catches.

use std::fs;
use std::path::Path;

/// Generic, platform-agnostic trees. Relative to this crate's manifest dir; all
/// stay inside the repo.
const SCANNED: &[&str] = &[
    "../cerastream-core/src/preview",
    "../cerastream-core/src/config",
    "../cerastream-ipc/src",
];

/// The ONE documented exemption. `preview/mpp_tap.rs` names the Rockchip MPP
/// encoders, but it selects a PROGRAM-path format tap keyed off the
/// already-built program encoder's factory string — it chooses no encoder,
/// preview or otherwise (its own header: "program-path surgery, not preview
/// wiring"). `the_mpp_tap_exemption_stays_program_path_only` keeps the exemption
/// from quietly widening into preview selection.
const EXEMPT: &[&str] = &["preview/mpp_tap.rs"];

/// Hardware encoder factories. A generic module naming one has hardcoded a
/// board.
const FACTORIES: &[&str] = &[
    "mpph264enc",
    "mpph265enc",
    "qsvh264enc",
    "qsvh265enc",
    "nvv4l2h264enc",
    "nvv4l2h265enc",
];

/// Platform selectors. A generic module branching on one has a platform
/// conditional.
const PLATFORM_TOKENS: &[&str] = &["HardwareKind", "Rk3588", "Jetson", "N100"];

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// Replace every comment with spaces, leaving code — string literals included —
/// intact. `://` is not a comment start, so a `stun://host` literal survives
/// whole rather than being truncated mid-line.
fn strip_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < bytes.len() {
        let two = src.get(i..i + 2);
        if two == Some("//") && !(i > 0 && bytes[i - 1] == b':') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if two == Some("/*") {
            let mut depth = 1usize;
            i += 2;
            while i < bytes.len() && depth > 0 {
                match src.get(i..i + 2) {
                    Some("/*") => {
                        depth += 1;
                        i += 2;
                    }
                    Some("*/") => {
                        depth -= 1;
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
        } else {
            let ch = src[i..].chars().next().expect("char boundary");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

struct SourceFile {
    label: String,
    code: String,
}

fn collect(dir: &Path, root: &Path, out: &mut Vec<SourceFile>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {dir:?}: {e}")) {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect(&path, root, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let label = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let body = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
            out.push(SourceFile {
                label,
                code: strip_comments(&body),
            });
        }
    }
}

fn scanned_files() -> Vec<SourceFile> {
    let mut files = Vec::new();
    for rel in SCANNED {
        let root = crate_dir().join(rel);
        let anchor = root.parent().expect("scan root has a parent");
        collect(&root, anchor, &mut files);
    }
    assert!(
        !files.is_empty(),
        "scan found no sources — the paths in SCANNED have moved"
    );
    files
}

fn is_exempt(label: &str) -> bool {
    EXEMPT.iter().any(|e| label.ends_with(e))
}

#[test]
fn generic_modules_carry_no_platform_conditional_preview_encoder_selection() {
    let mut violations = Vec::new();
    for file in scanned_files() {
        if is_exempt(&file.label) {
            continue;
        }
        for needle in FACTORIES.iter().chain(PLATFORM_TOKENS) {
            if file.code.contains(needle) {
                violations.push(format!("{}: names `{needle}` in code", file.label));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "hardware preview must be selected ONLY through the HAL lookup \
         (cerastream_hal::preview_encoder_for), never by a platform conditional in a \
         generic module:\n  {}",
        violations.join("\n  ")
    );
}

/// The exemption is scoped to a program-path concern, so it must stay one:
/// `mpp_tap.rs` may name the MPP encoders, but the moment it names a platform
/// selector or reaches for the preview encode enum it has become the thing this
/// file forbids.
#[test]
fn the_mpp_tap_exemption_stays_program_path_only() {
    let file = scanned_files()
        .into_iter()
        .find(|f| is_exempt(&f.label))
        .expect("the exempted mpp_tap module must exist");
    for needle in PLATFORM_TOKENS.iter().chain(&["PreviewEncode"]) {
        assert!(
            !file.code.contains(needle),
            "{}: exemption covers the program-path format tap only, but it names `{needle}`",
            file.label
        );
    }
}

/// The scanner has to be able to see a violation. Plant one in a copy of a real
/// scanned file and confirm the same matching logic reports it — otherwise a
/// green run above could just mean the scan read nothing.
#[test]
fn the_scan_would_catch_a_planted_violation() {
    let planted = strip_comments(
        r#"
        fn preview_encoder(platform: HardwareKind) -> &'static str {
            match platform {
                HardwareKind::Rk3588 => "mpph264enc",
                _ => "x264enc",
            }
        }
        "#,
    );
    let hits: Vec<&&str> = FACTORIES
        .iter()
        .chain(PLATFORM_TOKENS)
        .filter(|n| planted.contains(**n))
        .collect();
    assert!(
        hits.len() >= 2,
        "the scan must flag both the factory literal and the platform selector, got {hits:?}"
    );
}

/// Comment stripping must not blind the scan to code on the same line, and must
/// not truncate a `://` string literal.
#[test]
fn comment_stripping_keeps_code_and_string_literals() {
    let stripped = strip_comments("let f = \"mpph264enc\"; // HardwareKind::Rk3588 in a comment\n");
    assert!(stripped.contains("mpph264enc"), "string literals survive");
    assert!(
        !stripped.contains("HardwareKind"),
        "comment text is not code"
    );
    assert!(
        strip_comments("let u = \"stun://host:1\";").contains("stun://host:1"),
        "`://` is not a comment start"
    );
}
