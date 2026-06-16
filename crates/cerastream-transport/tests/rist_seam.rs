//! The RIST seam (ADR-0001 §c). Two faces, selected by the `rist` cargo feature:
//!
//!   * **default (no `rist`)** — RIST is reserved-but-not-implemented: a typed
//!     `NotImplemented("rist")` at runtime (mirroring CeraUI's resolver) AND an
//!     uninhabited `Rist` enum that cannot be constructed at compile time
//!     (`tests/ui/rist_construct.rs`, a trybuild compile-fail).
//!   * **`--features rist`** — the seam is inhabited: `relay_protocol=rist` resolves
//!     to a real librist simple-profile transport. (The egress is proven by the
//!     `imp` round-trip unit test and `tests/rist_simple_profile.rs`.)

use cerastream_transport::{make_transport, RelayProtocol};

/// The two always-active protocols construct (lazily, unconnected) under either
/// feature — proving any `rist` behaviour is specific to RIST, not a blanket result.
#[test]
fn active_protocols_construct() {
    assert!(make_transport(RelayProtocol::Srt).is_ok());
    assert!(make_transport(RelayProtocol::Srtla).is_ok());
}

/// Default build: `rist` round-trips the protocol enum but is rejected at
/// construction with a typed `Unsupported`, before any socket work.
#[cfg(not(feature = "rist"))]
#[test]
fn rist_protocol_is_typed_unsupported() {
    use cerastream_transport::TransportError;
    // `Box<dyn Transport>` is intentionally not `Debug`; match, don't `unwrap_err`.
    match make_transport(RelayProtocol::Rist) {
        Err(TransportError::NotImplemented("rist")) => {}
        Err(other) => panic!("expected NotImplemented(\"rist\"), got {other:?}"),
        Ok(_) => panic!("RIST must be rejected, but a transport was constructed"),
    }
}

/// Default build: compile-time proof that `Rist` is uninhabited — constructing one
/// fails to compile. Under `--features rist` the seam is inhabited, so this premise
/// no longer holds and the guard is gated out.
#[cfg(not(feature = "rist"))]
#[test]
fn rist_cannot_be_constructed() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/rist_construct.rs");
}

/// Feature build: the `Err → Ok` flip landed — `relay_protocol=rist` now resolves to
/// a real transport behind `dyn Transport`, just like `srt`/`srtla`.
#[cfg(feature = "rist")]
#[test]
fn rist_protocol_is_inhabited() {
    assert!(
        make_transport(RelayProtocol::Rist).is_ok(),
        "with --features rist, RIST must resolve to a real transport"
    );
}
