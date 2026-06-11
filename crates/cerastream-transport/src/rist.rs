//! `Rist` — the RIST egress seam. RESERVED, NOT IMPLEMENTED (openspec change
//! `rist-support`; ADR-0001 §c, guardrail: seam only).
//!
//! `Rist` is UNINHABITED: it has no values, so a `Rist` transport can never be
//! constructed and no half-wired RIST path can ship by accident — attempting to
//! build one is a COMPILE error (see `tests/ui/rist_construct.rs`). The impl
//! exists only to prove the seam type-checks: every body is unreachable
//! (`match *self {}`). Landing RIST later = give `Rist` real state + bodies and
//! flip ONE arm of [`make_transport`] from `Err` to `Ok`; no existing variant
//! changes. This mirrors CeraUI `relay.schema.ts`, where `rist` is accepted by
//! the schema but rejected by the runtime resolver until the transport exists.

use crate::rtmp::{Rtmp, RtmpConfig};
use crate::srt_transport::SrtTransport;
use crate::transport::{RelayProtocol, Transport, TransportConfig, TransportError, TransportStats};

/// Uninhabited RIST seam — cannot be constructed (no variants). See the module
/// docs and `tests/ui/rist_construct.rs` for the compile-time proof.
pub enum Rist {}

impl Transport for Rist {
    fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
        // Unreachable: `self: &Rist` cannot exist.
        match *self {}
    }

    fn send(&self, _payload: &[u8]) -> Result<usize, TransportError> {
        match *self {}
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        match *self {}
    }

    fn stop(&self) {
        match *self {}
    }
}

/// Map CeraUI's `relay_protocol` onto a concrete transport, byte-for-byte the
/// policy in `relay.schema.ts`: `srtla` active (default), `srt` direct single-link,
/// `rist` rejected at runtime until implemented. RTMP is reached via a separate
/// output knob (Task 26), NOT through `relay_protocol`.
///
/// Construction is lazy: it returns an unconnected transport; the caller drives
/// [`Transport::start`] (so the reconnect controller can `stop`/`start` it). The
/// `rist` arm short-circuits to [`TransportError::NotImplemented`] before any
/// socket work — the typed `Unsupported` the RIST seam test asserts.
///
/// # Errors
/// Returns [`TransportError::NotImplemented`] for [`RelayProtocol::Rist`].
pub fn make_transport(protocol: RelayProtocol) -> Result<Box<dyn Transport>, TransportError> {
    match protocol {
        RelayProtocol::Srtla => Ok(Box::new(SrtTransport::srtla_feed())),
        RelayProtocol::Srt => Ok(Box::new(SrtTransport::srt_direct())),
        RelayProtocol::Rist => Err(TransportError::NotImplemented("rist")),
    }
}

/// Factory for the RTMP(S) output knob (Task 26). Kept beside the seam so the
/// transport-selection wiring is obvious. RTMP is the single active output when
/// selected — v1 has no parallel/multi-output fan-out.
#[must_use]
pub fn make_rtmp(cfg: RtmpConfig) -> Box<dyn Transport> {
    Box::new(Rtmp::new(cfg))
}
