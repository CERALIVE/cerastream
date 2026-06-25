//! The `Transport` trait and its data types — the single encoder↔transport seam
//! (ADR-0001 §c). The encoder side (the appsink callback) and the bitrate
//! controller (the 20 ms loop) only ever see `dyn Transport`; they never name a
//! concrete transport.

use std::fmt;

/// Full SRT payload: 7 MPEG-TS packets (188 × 7). ceracoder's default chunk.
pub const PAYLOAD_FULL: usize = 1316;
/// Reduced SRT payload: 6 MPEG-TS packets (188 × 6). ceracoder's `-r` mode.
pub const PAYLOAD_REDUCED: usize = 1128;
/// Default SRT latency, matching ceracoder's `-l` default.
pub const DEFAULT_LATENCY_MS: i32 = 2000;

/// The operator-requested SRT latency resolved against the receiver-advertised
/// maximum (`min(requested, latency_max_ms)`). `clamped` is `true` when the
/// request exceeded the cap, so the connect path can report the negotiation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedLatency {
    /// The operator-requested latency (ms).
    pub requested: i32,
    /// The latency actually applied to `SRTO_LATENCY` (ms), post-clamp.
    pub applied: i32,
    /// `true` when the request was clamped down to the receiver max.
    pub clamped: bool,
}

/// Distilled congestion snapshot the bitrate controller consumes. Modelled on the
/// SRT `CBytePerfMon` (`SRT_TRACEBSTATS`) fields ceracoder's balancers already use;
/// a field a transport cannot supply is `None` (e.g. RTMP has no SRT send buffer).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TransportStats {
    /// SRT `msRTT`.
    pub rtt_ms: f64,
    /// SRT `mbpsSendRate`.
    pub send_rate_mbps: f64,
    /// `SRTO_SNDDATA` — the primary send-buffer-depth signal.
    pub send_buf_pkts: Option<i32>,
    /// SRT `pktSndLossTotal` (delta, `srt_bstats(clear=1)`).
    pub pkt_send_loss: Option<i64>,
}

/// Connection parameters shared by every SRT-family transport.
///
/// `payload_size` selects ceracoder's full (`1316`, 7 TS) or reduced (`1128`,
/// 6 TS, `-r`) chunking. `stream_id` maps to `SRTO_STREAMID` and is stable across
/// reconnects (see `docs/notes/cloud-obs-compat.md` §5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportConfig {
    pub host: String,
    pub port: u16,
    pub stream_id: Option<String>,
    pub latency_ms: i32,
    /// Receiver-advertised latency ceiling (ms). When `Some`, `latency_ms` is
    /// clamped to it before reaching `SRTO_LATENCY` (see [`Self::resolve_latency`]).
    /// `None` ⇒ no cap (the operator value is used verbatim).
    pub latency_max_ms: Option<u32>,
    pub payload_size: usize,
}

impl TransportConfig {
    /// A config aimed at `host:port` with ceracoder's defaults (2000 ms latency,
    /// full 1316-byte payload, no stream id).
    #[must_use]
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            stream_id: None,
            latency_ms: DEFAULT_LATENCY_MS,
            latency_max_ms: None,
            payload_size: PAYLOAD_FULL,
        }
    }

    /// A loopback config — `127.0.0.1:port` — the exact endpoint shape
    /// `SrtlaFeed` aims at `srtla_send`'s listen port (ADR-0001 §b).
    #[must_use]
    pub fn loopback(port: u16) -> Self {
        Self::new("127.0.0.1", port)
    }

    /// Set `SRTO_STREAMID`.
    #[must_use]
    pub fn with_stream_id(mut self, stream_id: impl Into<String>) -> Self {
        self.stream_id = Some(stream_id.into());
        self
    }

    /// Set `SRTO_LATENCY` (ms).
    #[must_use]
    pub fn with_latency_ms(mut self, latency_ms: i32) -> Self {
        self.latency_ms = latency_ms;
        self
    }

    /// Set the receiver-advertised latency ceiling (ms). A configured
    /// `latency_ms` above this is clamped down to it at connect time.
    #[must_use]
    pub fn with_latency_max_ms(mut self, max_ms: u32) -> Self {
        self.latency_max_ms = Some(max_ms);
        self
    }

    /// Resolve the operator-requested `latency_ms` against `latency_max_ms`.
    ///
    /// Latency is a CONTINUOUS value (not a discrete bucket): any `latency_ms`
    /// passes through unchanged unless a receiver cap is set and the request
    /// exceeds it, in which case it is clamped to the cap. This is the single
    /// place the clamp decision is made, so both the connect path and tests read
    /// the same result.
    #[must_use]
    pub fn resolve_latency(&self) -> ResolvedLatency {
        let requested = self.latency_ms;
        match self.latency_max_ms {
            Some(max) if requested > max as i32 => ResolvedLatency {
                requested,
                applied: max as i32,
                clamped: true,
            },
            _ => ResolvedLatency {
                requested,
                applied: requested,
                clamped: false,
            },
        }
    }

    /// Use the reduced 1128-byte payload (6 TS packets) — ceracoder's `-r`.
    #[must_use]
    pub fn reduced_packet_size(mut self) -> Self {
        self.payload_size = PAYLOAD_REDUCED;
        self
    }
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self::new("127.0.0.1", 0)
    }
}

/// Transport-agnostic egress for the encoded TS stream.
///
/// `send` and `stats` run on SEPARATE threads and MUST be safe to call
/// concurrently on one instance — the proven ceracoder / PoC-B model where
/// `srt_send` and `srt_bstats` hit the same socket from two threads (libsrt locks
/// internally):
///   * `send`  — appsink streaming thread, once per encoded buffer.
///   * `stats` — 20 ms absolute-deadline bitrate-control thread (non-blocking).
///
/// Lifecycle (`start`/`stop`) lives behind interior mutability so one
/// `Arc<dyn Transport>` is shared by both threads.
pub trait Transport: Send + Sync {
    /// Connect / open the egress. Failure is reported, never panicked.
    fn start(&self, cfg: &TransportConfig) -> Result<(), TransportError>;

    /// Hand one encoded payload to the transport. The impl owns its OWN framing
    /// (SRT → 1316/1128-byte `srt_send` chunks), so the appsink callback stays
    /// transport-blind. Returns bytes accepted.
    fn send(&self, payload: &[u8]) -> Result<usize, TransportError>;

    /// Snapshot congestion signals for the controller. Cheap + non-blocking.
    /// Called every 20 ms; `Err` means "skip this tick".
    fn stats(&self) -> Result<TransportStats, TransportError>;

    /// Tear down the egress. Safe from any state.
    fn stop(&self);
}

/// Errors surfaced across the `Transport` boundary.
///
/// `Connect(reason)` carries the SRT reject reason (or a negative local-setup
/// code) so the reconnect controller can classify permanent vs transient
/// (see [`crate::reconnect::reason_is_permanent`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    /// Connect/handshake failed; `i32` is the SRT reject reason or a negative
    /// local-setup code (`-1` resolve, `-2` socket, `-4` sockopt).
    #[error("SRT connect failed (reason {0})")]
    Connect(i32),
    /// `srt_send` failed; `i32` is the libsrt error code.
    #[error("SRT send failed (code {0})")]
    Send(i32),
    /// A stats read failed this tick; the 20 ms loop treats it as "skip".
    #[error("SRT stats read failed (code {0})")]
    Stats(i32),
    /// Address resolution failed for `host:port`.
    #[error("failed to resolve {0}")]
    Resolve(String),
    /// `send`/`stats` called before `start` (or after `stop`).
    #[error("transport not connected")]
    NotConnected,
    /// The selected transport is a reserved seam, not yet implemented
    /// (e.g. `"rist"`). Mirrors CeraUI's runtime resolver rejecting `rist`.
    #[error("transport not implemented: {0}")]
    NotImplemented(&'static str),
}

/// CeraUI's `relay_protocol` enum — byte-for-byte `relay.schema.ts`
/// (`RELAY_PROTOCOLS = ['srtla', 'srt', 'rist']`). `srtla` is the active default,
/// `srt` is direct single-link, `rist` round-trips the schema but is rejected by
/// the runtime resolver until implemented (ADR-0001 §c).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayProtocol {
    /// Bonded loopback feed into `srtla_send` (default).
    Srtla,
    /// Direct single-link SRT.
    Srt,
    /// Reserved RIST seam — see [`crate::rist::Rist`].
    Rist,
}

impl fmt::Display for RelayProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Srtla => "srtla",
            Self::Srt => "srt",
            Self::Rist => "rist",
        })
    }
}
