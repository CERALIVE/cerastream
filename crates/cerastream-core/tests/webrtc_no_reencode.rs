//! Regression guard for the WebRTC tier's no-re-encode contract
//! (`docs/notes/webrtc-remote-preview.md`).
//!
//! The remote tier consumes the preview branch's ALREADY-encoded access units:
//! `appsrc → h264parse → rtph264pay → webrtcbin`. There is no encoder in it, and
//! there must never be one — a second encode would double the board's encode
//! load and silently undo the whole reason the tier taps a shared stream.
//!
//! Todo 8 gave the preview branch a hardware-encoder option. That makes "which
//! elements encode" a live question in this area of the tree for the first time,
//! so the contract is pinned here rather than left to review.
//!
//! The scan is deliberately source-level and NOT feature-gated: `webrtc` is an
//! off-by-default feature, so an assertion behind it would silently not run in
//! the normal gate. Comments are stripped before matching (the module documents
//! the no-re-encode rule in prose, which is not a violation); string literals are
//! kept, because a hardcoded encoder factory name is exactly what this catches.

use std::fs;
use std::path::PathBuf;

/// Every encoder factory this workspace knows about, software and hardware. One
/// appearing in the WebRTC consumer means the tier started re-encoding.
const ENCODER_FACTORIES: &[&str] = &[
    "x264enc",
    "x265enc",
    "mpph264enc",
    "mpph265enc",
    "nvv4l2h264enc",
    "nvv4l2h265enc",
    "qsvh264enc",
    "qsvh265enc",
    "openh264enc",
    "vp8enc",
    "vp9enc",
    "avenc_h264",
];

fn consumer_source() -> String {
    let path: PathBuf = [
        env!("CARGO_MANIFEST_DIR"),
        "src",
        "preview",
        "webrtc",
        "ice.rs",
    ]
    .iter()
    .collect();
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"))
}

/// Replace comments with nothing, leaving code — string literals included.
fn strip_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < bytes.len() {
        if src.get(i..i + 2) == Some("//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let ch = src[i..].chars().next().expect("char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[test]
fn the_webrtc_consumer_builds_no_encoder() {
    let code = strip_comments(&consumer_source());
    let found: Vec<&&str> = ENCODER_FACTORIES
        .iter()
        .filter(|f| code.contains(**f))
        .collect();
    assert!(
        found.is_empty(),
        "the WebRTC remote tier must consume the preview branch's existing access \
         units, never encode its own — but the consumer names {found:?}"
    );
}

/// The consumer's chain is parse → payload → transport. Pinning the element-name
/// list keeps an added stage visible in a diff instead of buried in a builder.
#[test]
fn the_consumer_chain_is_parse_payload_transport() {
    let code = strip_comments(&consumer_source());
    for expected in [
        "webrtc_appsrc",
        "webrtc_inparse",
        "webrtc_pay",
        "webrtc_bin",
    ] {
        assert!(
            code.contains(expected),
            "the consumer no longer names `{expected}` — the chain changed shape"
        );
    }
}

/// The scan has to be able to SEE a violation; a green run above must not just
/// mean the file was never read.
#[test]
fn the_scan_would_catch_a_planted_encoder() {
    let planted = strip_comments("let enc = make(\"x264enc\", \"webrtc_enc\")?; // re-encode\n");
    assert!(ENCODER_FACTORIES.iter().any(|f| planted.contains(f)));
    assert!(
        !planted.contains("re-encode"),
        "comment text must not be matched as code"
    );
}

/// The element-name constant the live tier exposes must stay encoder-free too.
/// Only compiled where the tier itself is.
#[cfg(feature = "webrtc")]
#[test]
fn the_exposed_element_names_contain_no_encoder() {
    for name in cerastream_core::preview::WEBRTC_ELEMENT_NAMES {
        assert!(
            !ENCODER_FACTORIES.iter().any(|f| name.contains(f)),
            "`{name}` looks like an encoder in the WebRTC consumer's element list"
        );
    }
}
