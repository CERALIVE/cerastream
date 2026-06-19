//! `Rist` — the RIST simple-profile egress (openspec change `rist-support`;
//! ADR-0001 §c). Two faces, selected by the `rist` cargo feature:
//!
//!   * **default (no `rist`)** — `Rist` is UNINHABITED (`enum Rist {}`): it has no
//!     values, so a RIST transport can never be constructed and no half-wired path
//!     can ship by accident (compile-time proof in `tests/ui/rist_construct.rs`).
//!     [`make_transport`] rejects `rist` with `NotImplemented`, mirroring CeraUI's
//!     runtime resolver. This is the seam the device-free CI gate exercises.
//!   * **`--features rist`** — `Rist` is a real librist simple-profile sender (no
//!     man-in-the-middle: the engine process holds the librist context directly,
//!     exactly as it holds the libsrt socket), and [`make_transport`] returns it.
//!
//! Enabling RIST is therefore the single `Err → Ok` flip ADR-0001 promised, behind
//! an opt-in feature (librist is absent from the default dev/CI image, like the
//! `webrtc` feature's gst-plugins-bad dependency).

use crate::rtmp::{Rtmp, RtmpConfig};
use crate::srt_transport::SrtTransport;
use crate::transport::{RelayProtocol, Transport, TransportError};

#[cfg(not(feature = "rist"))]
use crate::transport::TransportConfig;

#[cfg(feature = "rist")]
mod imp {
    use std::ffi::CString;
    use std::os::raw::{c_int, c_void};
    use std::ptr;
    use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
    use std::sync::OnceLock;
    use std::time::Instant;

    use crate::rist_ffi;
    use crate::transport::{Transport, TransportConfig, TransportError, TransportStats};

    /// Full RTP/TS payload: 7 MPEG-TS packets (188 × 7). One `rist_sender_data_write`
    /// emits one simple-profile RTP packet, so segment to this MTU-friendly,
    /// TS-aligned chunk — the same framing discipline the SRT path applies.
    const RIST_RTP_TS_CHUNK: usize = 1316;

    // Negative local-setup codes carried by `TransportError::Connect`, distinct from
    // the SRT path's `-1..-4` so operator logs name the failing RIST step.
    const ERR_ODD_PORT: c_int = -10;
    const ERR_CTX_CREATE: c_int = -11;
    const ERR_PEER_CONFIG: c_int = -12;
    const ERR_PEER_CREATE: c_int = -13;
    const ERR_START: c_int = -14;

    /// Monotonic base so `stats()` can compute an egress rate lock-free.
    fn base() -> Instant {
        static BASE: OnceLock<Instant> = OnceLock::new();
        *BASE.get_or_init(Instant::now)
    }

    /// The concrete RIST simple-profile sender. The live `rist_ctx` is held in an
    /// [`AtomicPtr`] and shared lock-free by the send thread (appsink callback) and
    /// the 20 ms stats thread — the same model as [`SrtTransport`](crate::SrtTransport),
    /// since librist serializes internally. The logging settings outlive the context
    /// they were handed to, so they are owned alongside it and freed only after
    /// `rist_destroy`.
    pub struct Rist {
        ctx: AtomicPtr<rist_ffi::rist_ctx>,
        logging: AtomicPtr<rist_ffi::rist_logging_settings>,
        bytes_sent: AtomicU64,
        start_ns: AtomicU64,
    }

    impl Rist {
        #[must_use]
        pub fn new() -> Self {
            Self {
                ctx: AtomicPtr::new(ptr::null_mut()),
                logging: AtomicPtr::new(ptr::null_mut()),
                bytes_sent: AtomicU64::new(0),
                start_ns: AtomicU64::new(0),
            }
        }

        #[must_use]
        pub fn is_connected(&self) -> bool {
            !self.ctx.load(Ordering::Acquire).is_null()
        }

        /// Build a started librist simple-profile sender aimed at `host:port`.
        /// Returns the live context + its owned logging settings, cleaning up every
        /// partial allocation on any failure (no leak on the error path).
        fn connect(
            cfg: &TransportConfig,
        ) -> Result<
            (
                *mut rist_ffi::rist_ctx,
                *mut rist_ffi::rist_logging_settings,
            ),
            TransportError,
        > {
            // Simple profile reserves the odd port+1 for RTCP, so the data port must
            // be even (VSF TR-06-1) — reject odd before any FFI work.
            if !cfg.port.is_multiple_of(2) {
                return Err(TransportError::Connect(ERR_ODD_PORT));
            }

            // Logging disabled (level + socket match LOGGING_SETTINGS_INITIALIZER, so
            // librist never writes to a stray fd). librist stores the pointer, so it
            // is heap-owned and lives until the context is destroyed.
            let logging = {
                // SAFETY: the struct is plain data; zero-init then set the two fields
                // librist reads (level, socket) to their disabled sentinels.
                let mut settings: rist_ffi::rist_logging_settings = unsafe { std::mem::zeroed() };
                settings.log_level = rist_ffi::rist_log_level_RIST_LOG_DISABLE;
                settings.log_socket = -1;
                Box::into_raw(Box::new(settings))
            };

            // SAFETY: out-pointers are valid locals; `logging` is a live heap pointer.
            let mut ctx: *mut rist_ffi::rist_ctx = ptr::null_mut();
            let rc = unsafe {
                rist_ffi::rist_sender_create(
                    &mut ctx,
                    rist_ffi::rist_profile_RIST_PROFILE_SIMPLE,
                    0,
                    logging,
                )
            };
            if rc != 0 || ctx.is_null() {
                // SAFETY: reclaim the logging box we just leaked; ctx is null/unused.
                unsafe { drop(Box::from_raw(logging)) };
                return Err(TransportError::Connect(if rc != 0 {
                    rc
                } else {
                    ERR_CTX_CREATE
                }));
            }

            // SAFETY: ctx is live; add_peer parses the caller URL and attaches a peer.
            if let Err(e) = unsafe { add_peer(ctx, &cfg.host, cfg.port, PeerRole::Caller) } {
                cleanup(ctx, logging);
                return Err(e);
            }

            // SAFETY: ctx is live and has a peer; rist_start arms the sender threads.
            if unsafe { rist_ffi::rist_start(ctx) } != 0 {
                cleanup(ctx, logging);
                return Err(TransportError::Connect(ERR_START));
            }

            Ok((ctx, logging))
        }
    }

    impl Default for Rist {
        fn default() -> Self {
            Self::new()
        }
    }

    /// Destroy a live context then free the logging settings it referenced — order
    /// matters: librist may touch the logging pointer while tearing the context down.
    /// If `rist_destroy` reports failure the context may still reference `logging`,
    /// so the settings are LEAKED (and logged) rather than freed — a bounded
    /// one-time leak is the safe trade against a use-after-free.
    fn cleanup(ctx: *mut rist_ffi::rist_ctx, logging: *mut rist_ffi::rist_logging_settings) {
        cleanup_with(
            ctx.is_null(),
            logging.is_null(),
            // SAFETY: `ctx` was produced by this module and passed in exactly once,
            // so destroying it here is not a double-free.
            || unsafe { rist_ffi::rist_destroy(ctx) },
            // SAFETY: `logging` is a live `Box::into_raw` pointer from this module;
            // only reached on a clean destroy, when librist no longer references it.
            || unsafe { drop(Box::from_raw(logging)) },
        );
    }

    /// Core of [`cleanup`], parameterized over the destroy FFI and the logging free
    /// so the leak-on-failure path is unit-testable without a real librist context.
    /// `rist_destroy` returns 0 on success and a negative code on failure; the
    /// logging settings are freed only on a clean (`rc == 0`) teardown, otherwise
    /// leaked to avoid touching memory librist may still reference.
    fn cleanup_with(
        ctx_is_null: bool,
        logging_is_null: bool,
        destroy: impl FnOnce() -> c_int,
        free_logging: impl FnOnce(),
    ) {
        let destroy_rc = if ctx_is_null { 0 } else { destroy() };
        if logging_is_null {
            return;
        }
        if destroy_rc == 0 {
            free_logging();
        } else {
            eprintln!(
                "cerastream-transport: rist_destroy failed (code {destroy_rc}); leaking logging settings to avoid use-after-free"
            );
        }
    }

    /// Whether a peer connects out (`rist://host`) or listens (`rist://@host`). The
    /// `@` prefix is librist's caller-vs-listener selector.
    #[derive(Clone, Copy)]
    enum PeerRole {
        Caller,
        // Only the in-process loopback test creates a listener peer; the production
        // sender is caller-only.
        #[cfg_attr(not(test), allow(dead_code))]
        Listener,
    }

    /// Parse a `rist://[@]host:port` URL into a peer config and attach it to `ctx`.
    /// Going through `rist_parse_address2` (librist's own URL parser) populates the
    /// address family, port, and caller/listener flag correctly for IPv4, IPv6, and
    /// hostnames — the manual struct path mis-handles them.
    ///
    /// # Safety
    /// `ctx` must be a live RIST context.
    unsafe fn add_peer(
        ctx: *mut rist_ffi::rist_ctx,
        host: &str,
        port: u16,
        role: PeerRole,
    ) -> Result<(), TransportError> {
        let at = match role {
            PeerRole::Caller => "",
            PeerRole::Listener => "@",
        };
        let url = CString::new(format!("rist://{at}{host}:{port}"))
            .map_err(|_| TransportError::Resolve(host.to_string()))?;

        let mut pc: *mut rist_ffi::rist_peer_config = ptr::null_mut();
        if rist_ffi::rist_parse_address2(url.as_ptr(), &mut pc) < 0 || pc.is_null() {
            return Err(TransportError::Connect(ERR_PEER_CONFIG));
        }
        let mut peer: *mut rist_ffi::rist_peer = ptr::null_mut();
        let create_rc = rist_ffi::rist_peer_create(ctx, &mut peer, pc);
        rist_ffi::rist_peer_config_free2(&mut pc);
        if create_rc != 0 {
            return Err(TransportError::Connect(ERR_PEER_CREATE));
        }
        Ok(())
    }

    impl Transport for Rist {
        fn start(&self, cfg: &TransportConfig) -> Result<(), TransportError> {
            let (ctx, logging) = Self::connect(cfg)?;
            // Commit, then tear down any previous context (a reconnect drives
            // stop→start, but be defensive). Destroy the old context before freeing
            // its logging, mirroring `cleanup`'s order.
            let old_ctx = self.ctx.swap(ctx, Ordering::AcqRel);
            let old_logging = self.logging.swap(logging, Ordering::AcqRel);
            cleanup(old_ctx, old_logging);
            self.bytes_sent.store(0, Ordering::Relaxed);
            self.start_ns
                .store(base().elapsed().as_nanos() as u64, Ordering::Release);
            Ok(())
        }

        fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
            let ctx = self.ctx.load(Ordering::Acquire);
            if ctx.is_null() {
                return Err(TransportError::NotConnected);
            }
            // Impl owns its framing: one RTP packet per write, segmented to a
            // TS-aligned MTU-friendly chunk, exactly as the SRT path chunks srt_send.
            let mut sent = 0usize;
            for part in payload.chunks(RIST_RTP_TS_CHUNK) {
                // SAFETY: zero-init plain data; set only the two input fields librist
                // reads for a sender write (ts_ntp/seq are populated by the lib).
                let mut block: rist_ffi::rist_data_block = unsafe { std::mem::zeroed() };
                block.payload = part.as_ptr().cast::<c_void>();
                block.payload_len = part.len();
                // SAFETY: ctx was loaded live; librist tolerates a concurrent stop by
                // returning an error, which we propagate.
                let n = unsafe { rist_ffi::rist_sender_data_write(ctx, &block) };
                if n < 0 {
                    return Err(TransportError::Send(n));
                }
                sent += n as usize;
            }
            self.bytes_sent.fetch_add(sent as u64, Ordering::Relaxed);
            Ok(sent)
        }

        fn stats(&self) -> Result<TransportStats, TransportError> {
            // librist surfaces RTT/retransmit counters through a push callback, not a
            // poll, so the lock-free signal this tick is the egress-rate estimate —
            // the same honest shape the RTMP transport reports.
            if self.ctx.load(Ordering::Acquire).is_null() {
                return Err(TransportError::NotConnected);
            }
            let start_ns = self.start_ns.load(Ordering::Acquire);
            let bytes = self.bytes_sent.load(Ordering::Relaxed);
            let now_ns = base().elapsed().as_nanos() as u64;
            let send_rate_mbps = if now_ns > start_ns {
                let secs = (now_ns - start_ns) as f64 / 1e9;
                (bytes as f64 * 8.0) / secs / 1e6
            } else {
                0.0
            };
            Ok(TransportStats {
                rtt_ms: 0.0,
                send_rate_mbps,
                send_buf_pkts: None,
                pkt_send_loss: None,
            })
        }

        fn stop(&self) {
            let ctx = self.ctx.swap(ptr::null_mut(), Ordering::AcqRel);
            let logging = self.logging.swap(ptr::null_mut(), Ordering::AcqRel);
            cleanup(ctx, logging);
        }
    }

    impl Drop for Rist {
        fn drop(&mut self) {
            self.stop();
        }
    }

    /// In-process librist *receiver* for the loopback round-trip test — the RIST
    /// analogue of `srt.rs`'s `test_listener`. A real receiver is required because
    /// the simple-profile sender only flushes media once a peer proves alive over
    /// RTCP; a passive UDP socket never gets there. Sender-only production code never
    /// needs this, so it is test-gated and lives next to the FFI it wraps.
    #[cfg(test)]
    pub(crate) mod test_receiver {
        use super::*;
        use std::os::raw::c_int;

        pub struct Receiver {
            ctx: *mut rist_ffi::rist_ctx,
            logging: *mut rist_ffi::rist_logging_settings,
            pub port: u16,
        }

        impl Receiver {
            /// Bind a simple-profile listener on an EVEN loopback port. The free port
            /// is probed with a throwaway std bind (simple profile reserves port+1 for
            /// RTCP, so it must be even); librist then binds it.
            pub fn bind_even() -> Self {
                for _ in 0..64 {
                    let Some(port) = probe_free_even_port() else {
                        continue;
                    };
                    if let Some(rx) = Self::try_bind(port) {
                        return rx;
                    }
                }
                panic!("could not stand up a librist receiver on an even loopback port");
            }

            fn try_bind(port: u16) -> Option<Self> {
                // SAFETY: disabled-logging settings (level/socket sentinels) handed to
                // a fresh receiver context; every FFI return code is checked.
                unsafe {
                    let mut settings: rist_ffi::rist_logging_settings = std::mem::zeroed();
                    settings.log_level = rist_ffi::rist_log_level_RIST_LOG_DISABLE;
                    settings.log_socket = -1;
                    let logging = Box::into_raw(Box::new(settings));

                    let mut ctx: *mut rist_ffi::rist_ctx = ptr::null_mut();
                    if rist_ffi::rist_receiver_create(
                        &mut ctx,
                        rist_ffi::rist_profile_RIST_PROFILE_SIMPLE,
                        logging,
                    ) != 0
                        || ctx.is_null()
                    {
                        drop(Box::from_raw(logging));
                        return None;
                    }
                    rist_ffi::rist_receiver_set_output_fifo_size(ctx, 1024);

                    if add_peer(ctx, "127.0.0.1", port, PeerRole::Listener).is_err()
                        || rist_ffi::rist_start(ctx) != 0
                    {
                        cleanup(ctx, logging);
                        return None;
                    }
                    Some(Receiver { ctx, logging, port })
                }
            }

            /// Pull one decapsulated payload from the receiver fifo, or `None` if none
            /// arrived within `timeout_ms`.
            pub fn read(&self, timeout_ms: c_int) -> Option<Vec<u8>> {
                // SAFETY: ctx is live; data_read2 populates a ref-counted block we free
                // immediately after copying its payload out.
                unsafe {
                    let mut block: *mut rist_ffi::rist_data_block = ptr::null_mut();
                    let rc = rist_ffi::rist_receiver_data_read2(self.ctx, &mut block, timeout_ms);
                    if rc < 1 || block.is_null() {
                        return None;
                    }
                    let b = &*block;
                    let payload =
                        std::slice::from_raw_parts(b.payload.cast::<u8>(), b.payload_len).to_vec();
                    rist_ffi::rist_receiver_data_block_free2(&mut block);
                    Some(payload)
                }
            }
        }

        impl Drop for Receiver {
            fn drop(&mut self) {
                cleanup(self.ctx, self.logging);
            }
        }

        fn probe_free_even_port() -> Option<u16> {
            let sock = std::net::UdpSocket::bind("127.0.0.1:0").ok()?;
            let port = sock.local_addr().ok()?.port();
            port.is_multiple_of(2).then_some(port)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::transport::{Transport, TransportConfig};
        use std::time::{Duration, Instant};

        fn synthetic_ts(packets: usize) -> Vec<u8> {
            let mut buf = vec![0u8; packets * 188];
            for (i, b) in buf.iter_mut().enumerate() {
                *b = if i % 188 == 0 { 0x47 } else { (i & 0xff) as u8 };
            }
            buf
        }

        #[test]
        fn rist_simple_profile_roundtrip() {
            let rx = test_receiver::Receiver::bind_even();
            let tx = Rist::new();
            tx.start(&TransportConfig::new("127.0.0.1", rx.port))
                .expect("rist sender must start");

            let frame = synthetic_ts(7);
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut received = None;
            while Instant::now() < deadline {
                tx.send(&frame).expect("rist send must accept the TS frame");
                if let Some(payload) = rx.read(50) {
                    received = Some(payload);
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            tx.stop();

            let payload =
                received.expect("a TS payload must round-trip through a real librist receiver");
            assert_eq!(
                payload[0], 0x47,
                "round-tripped simple-profile payload must start with a TS sync byte"
            );
            assert_eq!(
                payload.len() % 188,
                0,
                "payload must be whole 188-byte TS packets"
            );
        }

        #[test]
        fn odd_data_port_is_rejected() {
            let tx = Rist::new();
            assert!(
                tx.start(&TransportConfig::new("127.0.0.1", 5001)).is_err(),
                "simple profile must reject an odd data port"
            );
            assert!(!tx.is_connected());
        }

        #[test]
        fn cleanup_leaks_logging_when_destroy_fails() {
            let freed = std::cell::Cell::new(false);
            cleanup_with(false, false, || -1, || freed.set(true));
            assert!(
                !freed.get(),
                "logging must be leaked (not freed) when rist_destroy fails, or it is a use-after-free"
            );
        }

        #[test]
        fn cleanup_frees_logging_when_destroy_succeeds() {
            let freed = std::cell::Cell::new(false);
            cleanup_with(false, false, || 0, || freed.set(true));
            assert!(
                freed.get(),
                "logging must be freed once rist_destroy succeeds and the context lets go of it"
            );
        }
    }
}

#[cfg(feature = "rist")]
pub use imp::Rist;

/// Uninhabited RIST seam — cannot be constructed (no variants). See the module
/// docs and `tests/ui/rist_construct.rs` for the compile-time proof. Inhabited
/// only under `--features rist`.
#[cfg(not(feature = "rist"))]
pub enum Rist {}

#[cfg(not(feature = "rist"))]
impl Transport for Rist {
    fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
        // Unreachable: `self: &Rist` cannot exist.
        match *self {}
    }

    fn send(&self, _payload: &[u8]) -> Result<usize, TransportError> {
        match *self {}
    }

    fn stats(&self) -> Result<crate::transport::TransportStats, TransportError> {
        match *self {}
    }

    fn stop(&self) {
        match *self {}
    }
}

/// The `rist` arm of [`make_transport`], split out so the one decision that flips
/// with the feature lives in one place: rejected (`NotImplemented`) by default, a
/// real librist sender under `--features rist`.
#[cfg(not(feature = "rist"))]
fn rist_transport() -> Result<Box<dyn Transport>, TransportError> {
    Err(TransportError::NotImplemented("rist"))
}

#[cfg(feature = "rist")]
fn rist_transport() -> Result<Box<dyn Transport>, TransportError> {
    Ok(Box::new(Rist::new()))
}

/// Map CeraUI's `relay_protocol` onto a concrete transport, byte-for-byte the
/// policy in `relay.schema.ts`: `srtla` active (default), `srt` direct single-link,
/// `rist` a native librist simple-profile sender when built `--features rist` (else
/// rejected at runtime until librist is linked). RTMP is reached via a separate
/// output knob (Task 26), NOT through `relay_protocol`.
///
/// Construction is lazy: it returns an unconnected transport; the caller drives
/// [`Transport::start`] (so the reconnect controller can `stop`/`start` it).
///
/// # Errors
/// Returns [`TransportError::NotImplemented`] for [`RelayProtocol::Rist`] when the
/// `rist` feature is off.
pub fn make_transport(protocol: RelayProtocol) -> Result<Box<dyn Transport>, TransportError> {
    match protocol {
        RelayProtocol::Srtla => Ok(Box::new(SrtTransport::srtla_feed())),
        RelayProtocol::Srt => Ok(Box::new(SrtTransport::srt_direct())),
        RelayProtocol::Rist => rist_transport(),
    }
}

/// Factory for the RTMP(S) output knob (Task 26). Kept beside the seam so the
/// transport-selection wiring is obvious. RTMP is the single active output when
/// selected — v1 has no parallel/multi-output fan-out.
#[must_use]
pub fn make_rtmp(cfg: RtmpConfig) -> Box<dyn Transport> {
    Box::new(Rtmp::new(cfg))
}
