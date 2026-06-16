//! RIST simple-profile egress through the PUBLIC swappable seam (feature `rist`).
//!
//! The in-process sender↔receiver round-trip that proves real simple-profile bytes
//! flow is the `imp` unit test (it needs the crate-private librist receiver helper).
//! This integration test exercises what an external caller sees: `relay_protocol =
//! rist` now resolves to a real transport reachable as `dyn Transport`, and the
//! simple-profile even-data-port invariant (VSF TR-06-1) is enforced — all without
//! a network peer, so it runs anywhere librist is linked.

#![cfg(feature = "rist")]

use cerastream_transport::{make_transport, RelayProtocol, TransportConfig};

#[test]
fn rist_protocol_resolves_to_a_transport() {
    assert!(
        make_transport(RelayProtocol::Rist).is_ok(),
        "with --features rist, relay_protocol=rist must resolve to a real transport"
    );
}

#[test]
fn rist_enforces_even_data_port_and_starts_on_even() {
    let odd = make_transport(RelayProtocol::Rist).expect("rist transport");
    assert!(
        odd.start(&TransportConfig::new("127.0.0.1", 5001)).is_err(),
        "simple profile reserves the odd port+1 for RTCP, so an odd data port is rejected"
    );

    // An even data port starts cleanly (the caller is fire-and-forget; no live peer
    // is required to arm the sender) and accepts an encoded buffer.
    let even = make_transport(RelayProtocol::Rist).expect("rist transport");
    even.start(&TransportConfig::new("127.0.0.1", 5000))
        .expect("an even data port must start");
    let ts = vec![0x47u8; 1316];
    assert!(
        even.send(&ts).is_ok(),
        "the started RIST sender must accept a TS buffer"
    );
    even.stop();
}
