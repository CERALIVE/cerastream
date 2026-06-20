//! Transport-trait conformance for `Rtmp`, run through the SAME generic suite the SRT
//! transports satisfy — the proof that RTMP is pluggable behind `dyn Transport` with no
//! change at the encoder/bitrate call sites (ADR-0001 §c).
//!
//! [`assert_unstarted_conformance`] is the shared, server-independent contract every
//! concrete transport must honour; it runs unchanged against `Rtmp`, both `SrtTransport`
//! roles, and a local mock. `Rtmp::mock()` (FLV → `fakesink`) additionally exercises the
//! full start → send → stats → stop lifecycle with no network.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cerastream_transport::{
    Rtmp, RtmpConfig, SrtTransport, Transport, TransportConfig, TransportError, TransportStats,
};

#[derive(Default)]
struct MockTransport {
    started: AtomicBool,
    sent: Mutex<Vec<Vec<u8>>>,
}

impl Transport for MockTransport {
    fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
        self.started.store(true, Ordering::Release);
        Ok(())
    }
    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        if !self.started.load(Ordering::Acquire) {
            return Err(TransportError::NotConnected);
        }
        self.sent.lock().unwrap().push(payload.to_vec());
        Ok(payload.len())
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        if !self.started.load(Ordering::Acquire) {
            return Err(TransportError::NotConnected);
        }
        Ok(TransportStats::default())
    }
    fn stop(&self) {
        self.started.store(false, Ordering::Release);
    }
}

/// The server-independent slice of the `Transport` contract: before `start`, both
/// data-plane calls report `NotConnected`, and `stop` is safe from any state.
fn assert_unstarted_conformance(tx: &dyn Transport) {
    assert!(matches!(tx.send(b"x"), Err(TransportError::NotConnected)));
    assert!(matches!(tx.stats(), Err(TransportError::NotConnected)));
    tx.stop(); // safe before start
    tx.stop(); // idempotent
}

#[test]
fn unstarted_contract_holds_for_every_transport() {
    let transports: Vec<Box<dyn Transport>> = vec![
        Box::new(Rtmp::mock()),
        Box::new(Rtmp::new(RtmpConfig::new("rtmp://127.0.0.1:1935/live/key"))),
        Box::new(SrtTransport::srt_direct().expect("reaper thread must spawn")),
        Box::new(SrtTransport::srtla_feed().expect("reaper thread must spawn")),
        Box::new(MockTransport::default()),
    ];
    for tx in &transports {
        assert_unstarted_conformance(tx.as_ref());
    }
}

/// One null MPEG-TS packet (sync byte `0x47`, null PID `0x1FFF`): a valid 188-byte TS
/// unit `appsrc`/`tsdemux` accept, so `send` exercises the real push path.
fn null_ts_packet() -> Vec<u8> {
    let mut pkt = vec![0u8; 188];
    pkt[0] = 0x47;
    pkt[1] = 0x1F;
    pkt[2] = 0xFF;
    pkt[3] = 0x10;
    pkt
}

#[test]
fn rtmp_mock_full_lifecycle() {
    let tx = Rtmp::mock();
    let cfg = TransportConfig::loopback(0);

    assert!(matches!(tx.send(b"x"), Err(TransportError::NotConnected)));

    tx.start(&cfg)
        .expect("mock rtmp pipeline starts to fakesink");
    tx.start(&cfg).expect("start is idempotent");

    let pkt = null_ts_packet();
    assert_eq!(tx.send(&pkt).expect("send accepts a TS packet"), pkt.len());

    let stats = tx.stats().expect("stats available while running");
    assert_eq!(stats.send_buf_pkts, None, "RTMP/TCP has no SRT send buffer");
    assert_eq!(
        stats.pkt_send_loss, None,
        "RTMP/TCP has no SRT loss counter"
    );
    assert_eq!(stats.rtt_ms, 0.0, "RTMP exposes no RTT");

    tx.stop();
    assert!(matches!(tx.send(&pkt), Err(TransportError::NotConnected)));
    tx.stop(); // idempotent after stop
}

#[test]
fn rtmp_is_shareable_across_send_and_stats_threads() {
    let tx: Arc<dyn Transport> = Arc::new(Rtmp::mock());
    tx.start(&TransportConfig::loopback(0)).unwrap();

    let pkt = null_ts_packet();
    let tx_send = Arc::clone(&tx);
    let sender = std::thread::spawn(move || {
        for _ in 0..50 {
            let _ = tx_send.send(&pkt);
        }
    });
    for _ in 0..50 {
        let _ = tx.stats();
    }
    sender.join().unwrap();
    tx.stop();
}
