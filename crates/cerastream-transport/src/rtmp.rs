//! `Rtmp` — egress stub reserved for Task 26 (librtmp/FFI, FLV framing).
//!
//! RTMP is reached via a separate output knob in Task 26, NOT through
//! `relay_protocol` (whose enum is exactly `srtla | srt | rist`), so it is not
//! wired into [`make_transport`](crate::make_transport). The type exists and
//! type-checks against the trait today; every method reports
//! [`TransportError::NotImplemented`] until Task 26 fills it in.

use crate::transport::{Transport, TransportConfig, TransportError, TransportStats};

/// RTMP output — reserved stub (Task 26). Constructs, but does not stream yet.
#[derive(Debug, Default)]
pub struct Rtmp {
    _private: (),
}

impl Rtmp {
    /// Construct the (non-functional) RTMP stub.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Transport for Rtmp {
    fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
        Err(TransportError::NotImplemented("rtmp"))
    }

    fn send(&self, _payload: &[u8]) -> Result<usize, TransportError> {
        Err(TransportError::NotImplemented("rtmp"))
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotImplemented("rtmp"))
    }

    fn stop(&self) {}
}
