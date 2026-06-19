//! `SrtTransport` — the one concrete `appsink → libsrt FFI` egress (ADR-0001 §a).
//!
//! It is reached only through `dyn Transport`. `SrtDirect` (single-link) and
//! `SrtlaFeed` (loopback into `srtla_send`) are the two named [`SrtRole`]
//! configurations of this single type — `SrtlaFeed` stays a NAMED variant because
//! it is the exact seam a future in-process Rust bond slots into (ADR-0001 Oracle
//! caution 2). The two differ only in endpoint + intent, never in send/stats.
//!
//! The live `SRTSOCKET` is held in an [`AtomicI32`] and shared lock-free by the
//! send thread (appsink callback) and the 20 ms stats thread — the proven
//! ceracoder / PoC-B model where `srt_send` and `srt_bstats` hit the same socket
//! concurrently (libsrt locks internally). `stats()` never blocks behind `start`/
//! `stop`; it reads the atomic and either talks to a live socket or returns
//! "skip this tick".

use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

use crate::ffi;
use crate::srt;
use crate::transport::{Transport, TransportConfig, TransportError, TransportStats};

/// Which named configuration of [`SrtTransport`] this is. Behaviourally identical
/// SRT senders; the variant preserves the `SrtlaFeed` seam (ADR-0001 §c).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrtRole {
    /// `SrtDirect` — direct single-link SRT to an ingest endpoint.
    Direct,
    /// `SrtlaFeed` — SRT over loopback into `srtla_send`'s listen port. The swap
    /// point for a future in-process Rust bond.
    SrtlaFeed,
}

impl SrtRole {
    /// The CeraUI-facing name (`"SrtDirect"` / `"SrtlaFeed"`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Direct => "SrtDirect",
            Self::SrtlaFeed => "SrtlaFeed",
        }
    }
}

/// The concrete SRT transport. Construct via [`SrtTransport::srt_direct`] or
/// [`SrtTransport::srtla_feed`]; drive via the [`Transport`] trait.
#[derive(Debug)]
pub struct SrtTransport {
    role: SrtRole,
    /// Live `SRTSOCKET`, or [`ffi::SRT_INVALID_SOCK`] (`-1`) when not connected.
    sock: AtomicI32,
    /// Chunk size for `srt_send` framing (1316 full / 1128 reduced).
    payload_size: AtomicUsize,
}

impl SrtTransport {
    fn new(role: SrtRole) -> Self {
        Self {
            role,
            sock: AtomicI32::new(ffi::SRT_INVALID_SOCK),
            payload_size: AtomicUsize::new(crate::transport::PAYLOAD_FULL),
        }
    }

    /// `SrtDirect` — a direct single-link SRT sender (CeraUI `relay_protocol = srt`).
    #[must_use]
    pub fn srt_direct() -> Self {
        Self::new(SrtRole::Direct)
    }

    /// `SrtlaFeed` — an SRT sender aimed at `srtla_send` over loopback (CeraUI
    /// `relay_protocol = srtla`, the active default). Byte-for-byte the stream
    /// `srtla_send` already consumes; `srtla` itself is untouched (ADR-0001 §b).
    #[must_use]
    pub fn srtla_feed() -> Self {
        Self::new(SrtRole::SrtlaFeed)
    }

    /// This transport's named role.
    #[must_use]
    pub fn role(&self) -> SrtRole {
        self.role
    }

    /// `true` while a live SRT socket is held.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.sock.load(Ordering::Acquire) != ffi::SRT_INVALID_SOCK
    }
}

impl Transport for SrtTransport {
    fn start(&self, cfg: &TransportConfig) -> Result<(), TransportError> {
        let sock = srt::connect(cfg)?;
        self.payload_size.store(cfg.payload_size, Ordering::Release);
        // Replace any previous socket (a reconnect drives stop→start, but be
        // defensive) and close the old one.
        let old = self.sock.swap(sock, Ordering::AcqRel);
        if old != ffi::SRT_INVALID_SOCK {
            // SAFETY: `old` was a live socket we owned and just detached. A close
            // error is logged inside `srt::close`; nothing to recover here.
            let _ = unsafe { srt::close(old) };
        }
        Ok(())
    }

    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        let sock = self.sock.load(Ordering::Acquire);
        if sock == ffi::SRT_INVALID_SOCK {
            return Err(TransportError::NotConnected);
        }
        let chunk = self.payload_size.load(Ordering::Acquire).max(1);

        // Impl owns its framing: segment into `srt_send` chunks (1316 / 1128),
        // exactly as ceracoder's appsink callback does.
        let mut sent = 0usize;
        for part in payload.chunks(chunk) {
            // SAFETY: `sock` was loaded live; libsrt tolerates a concurrent close
            // by returning an error, which we propagate.
            match unsafe { srt::send(sock, part) } {
                Ok(n) => sent += n as usize,
                Err(code) => return Err(TransportError::Send(code)),
            }
        }
        Ok(sent)
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        let sock = self.sock.load(Ordering::Acquire);
        if sock == ffi::SRT_INVALID_SOCK {
            return Err(TransportError::NotConnected);
        }
        // SAFETY: cheap, non-blocking reads on a live socket; a racing close
        // surfaces as Err → "skip this tick".
        let perf = unsafe { srt::bstats(sock) }.map_err(TransportError::Stats)?;
        let snd = unsafe { srt::snd_data(sock) }.ok();
        Ok(TransportStats {
            rtt_ms: perf.msRTT,
            send_rate_mbps: perf.mbpsSendRate,
            send_buf_pkts: snd,
            pkt_send_loss: Some(i64::from(perf.pktSndLossTotal)),
        })
    }

    fn stop(&self) {
        let sock = self.sock.swap(ffi::SRT_INVALID_SOCK, Ordering::AcqRel);
        if sock != ffi::SRT_INVALID_SOCK {
            // SAFETY: we exclusively detached `sock`; close is idempotent. A close
            // error is logged inside `srt::close`; nothing to recover here.
            let _ = unsafe { srt::close(sock) };
        }
    }
}

impl Drop for SrtTransport {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod loopback_tests {
    use super::*;
    use crate::srt::test_listener::Listener;
    use crate::transport::TransportConfig;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// A buffer of well-formed 188-byte MPEG-TS packets (sync byte `0x47`). Not a
    /// decodable stream — just correct framing for the real `srt_send` path.
    fn synthetic_ts(packets: usize) -> Vec<u8> {
        let mut buf = vec![0u8; packets * 188];
        for (i, b) in buf.iter_mut().enumerate() {
            *b = if i % 188 == 0 { 0x47 } else { (i & 0xff) as u8 };
        }
        buf
    }

    fn percentile(sorted: &[f64], p: f64) -> f64 {
        if sorted.is_empty() {
            return 0.0;
        }
        let idx = ((p / 100.0) * (sorted.len() as f64 - 1.0)).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    /// Drive the real libsrt FFI over an in-process loopback and run the 20 ms
    /// stats loop concurrently with sends — collecting wake-to-wake intervals.
    /// Returns `(bytes_sent, populated_ticks, sorted_intervals_ms)`.
    fn run_loopback(ticks: usize) -> (usize, usize, Vec<f64>) {
        let listener = Listener::bind();
        let tx: Arc<dyn Transport> = Arc::new(SrtTransport::srt_direct());
        let cfg = TransportConfig::loopback(listener.port).with_latency_ms(200);
        tx.start(&cfg).expect("connect to in-process SRT listener");

        // Background sender ~7 TS packets/iteration, lightly paced so the stats
        // cadence reflects the loop, not send contention (the PoC-B model).
        let stop = Arc::new(AtomicBool::new(false));
        let frame = synthetic_ts(7);
        let tx_send = Arc::clone(&tx);
        let stop_send = Arc::clone(&stop);
        let sender = std::thread::spawn(move || {
            let mut total = 0usize;
            while !stop_send.load(Ordering::Relaxed) {
                if let Ok(n) = tx_send.send(&frame) {
                    total += n;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            total
        });

        let mut intervals = Vec::with_capacity(ticks);
        let mut populated = 0usize;
        let mut last = Instant::now();
        let mut next = last + Duration::from_millis(20);
        for _ in 0..ticks {
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            }
            let wake = Instant::now();
            intervals.push((wake - last).as_secs_f64() * 1000.0);
            last = wake;
            if let Ok(s) = tx.stats() {
                if s.send_buf_pkts.is_some() && s.rtt_ms.is_finite() {
                    populated += 1;
                }
            }
            next += Duration::from_millis(20);
        }

        stop.store(true, Ordering::Relaxed);
        let sent = sender.join().unwrap();
        tx.stop();
        drop(listener);

        if !intervals.is_empty() {
            intervals.remove(0); // drop the startup transient, like the PoC
        }
        intervals.sort_by(|a, b| a.partial_cmp(b).unwrap());
        (sent, populated, intervals)
    }

    #[test]
    fn in_process_loopback_send_and_stats_are_live() {
        let ticks = 100;
        let (sent, populated, intervals) = run_loopback(ticks);

        assert!(sent > 0, "sender delivered no bytes over loopback");
        assert!(
            populated >= ticks * 8 / 10,
            "stats populated only {populated}/{ticks} ticks"
        );
        // Liveness sanity, NOT the strict gate: the loop holds a ~20 ms median
        // even under default parallel-test load. The strict p99 <= 25 ms check is
        // the #[ignore]d `cadence_p99_under_25ms` evidence test.
        let p50 = percentile(&intervals, 50.0);
        assert!(p50 < 40.0, "median stats interval {p50:.2} ms too high");
    }

    /// Strict cadence gate (evidence): the 20 ms loop's p99 wake-to-wake interval
    /// stays <= 25 ms over a long run concurrent with sends — the ADR-0001 /
    /// PoC-B invariant. `#[ignore]`d because percentile timing is load-sensitive;
    /// run on a quiet host:
    ///   cargo test -p cerastream-transport cadence_p99 -- --ignored --nocapture
    #[test]
    // Ignored: load-sensitive cadence measurement requires a quiet host to avoid
    // false failures from system noise. Run explicitly for evidence collection.
    #[ignore = "load-sensitive cadence measurement; run explicitly for evidence"]
    fn cadence_p99_under_25ms() {
        let ticks = 1500; // ~30 s at 20 ms
        let (sent, populated, intervals) = run_loopback(ticks);
        assert!(sent > 0);
        assert_eq!(populated, ticks, "every stats tick must read live counters");

        let p50 = percentile(&intervals, 50.0);
        let p99 = percentile(&intervals, 99.0);
        let max = intervals.last().copied().unwrap_or(0.0);
        let over = intervals.iter().filter(|&&v| v > 25.0).count();
        println!(
            "in-process 20ms stats loop: n={} p50={p50:.3}ms p99={p99:.3}ms max={max:.3}ms >25ms={over}",
            intervals.len()
        );
        assert!(p99 <= 25.0, "p99 {p99:.3} ms exceeds 25 ms gate");
    }
}
