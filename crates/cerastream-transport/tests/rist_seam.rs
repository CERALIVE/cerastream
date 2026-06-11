//! The RIST seam (ADR-0001 §c, guardrail: seam only, NO implementation).
//!
//! Two complementary proofs that RIST is reserved-but-not-implemented:
//!   * runtime — `make_transport(Rist)` returns a TYPED `NotImplemented("rist")`,
//!     mirroring CeraUI's runtime resolver rejecting `rist`;
//!   * compile-time — the uninhabited `Rist` enum cannot be constructed at all
//!     (`tests/ui/rist_construct.rs`, a trybuild compile-fail).

use cerastream_transport::{make_transport, RelayProtocol, TransportError};

/// `rist` round-trips the protocol enum but is rejected at construction with a
/// typed `Unsupported` — before any socket work.
#[test]
fn rist_protocol_is_typed_unsupported() {
    // `Box<dyn Transport>` is intentionally not `Debug`; match, don't `unwrap_err`.
    match make_transport(RelayProtocol::Rist) {
        Err(TransportError::NotImplemented("rist")) => {}
        Err(other) => panic!("expected NotImplemented(\"rist\"), got {other:?}"),
        Ok(_) => panic!("RIST must be rejected, but a transport was constructed"),
    }
}

/// The two active protocols DO construct (lazily, unconnected) — proving the
/// `rist` rejection is specific to RIST, not a blanket failure.
#[test]
fn active_protocols_construct() {
    assert!(make_transport(RelayProtocol::Srt).is_ok());
    assert!(make_transport(RelayProtocol::Srtla).is_ok());
}

/// Compile-time proof that `Rist` is uninhabited: attempting to construct one
/// fails to compile. Landing RIST later means giving `Rist` real state + bodies
/// and flipping the one `make_transport` arm — at which point this file's premise
/// changes and the seam test is revisited with the `rist-support` change.
#[test]
fn rist_cannot_be_constructed() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/rist_construct.rs");
}
