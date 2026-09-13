use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::engine::egress_signals::{SendBufferDetector, RTT_STALE_SAMPLES};
use crate::engine::transport::{EgressReconnectOutcome, ReconnectArm};
use cerastream_transport::reconnect::{ReconnectEpisode, ReconnectOutcome, ReconnectStep};
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};

struct DeadlineTransport {
    snapshot: Result<TransportStats, TransportError>,
    reads: AtomicUsize,
    starts: AtomicUsize,
    stops: AtomicUsize,
}

impl Transport for DeadlineTransport {
    fn stats(&self) -> Result<TransportStats, TransportError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.snapshot.clone()
    }

    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn stop(&self) {
        self.stops.fetch_add(1, Ordering::SeqCst);
    }

    fn send(&self, _: &[u8]) -> Result<usize, TransportError> {
        panic!("the deadline decision must not probe by sending")
    }
}

fn check_deadline(snapshot: Result<TransportStats, TransportError>, recovered: bool) {
    // Given: an episode armed by the real detector, driven on a virtual clock.
    let spy = Arc::new(DeadlineTransport {
        snapshot,
        reads: AtomicUsize::new(0),
        starts: AtomicUsize::new(0),
        stops: AtomicUsize::new(0),
    });
    let transport: Arc<dyn Transport> = spy.clone();
    let cfg = TransportConfig::loopback(9000);
    let mut episode = ReconnectEpisode::default();
    let mut detector = SendBufferDetector::default();
    let mut alarm_depth = None;
    for _ in 0..=RTT_STALE_SAMPLES {
        if detector.observe(264, 5.0) {
            alarm_depth = Some(264);
            episode.begin();
        }
    }
    assert_eq!(alarm_depth, Some(264));
    for now_ms in [0, 999] {
        assert_eq!(
            (ReconnectArm {
                transport: &transport,
                cfg: &cfg,
                episode: &mut episode
            })
            .poll(now_ms, &mut alarm_depth),
            None
        );
    }
    assert_eq!(spy.reads.load(Ordering::SeqCst), 0);
    assert_eq!(spy.stops.load(Ordering::SeqCst), 0);

    // When: the original 1000 ms deadline arrives, not one poll later.
    let outcome = ReconnectArm {
        transport: &transport,
        cfg: &cfg,
        episode: &mut episode,
    }
    .poll(1000, &mut alarm_depth);

    // Then: one fresh observation either retains the socket or replaces it now.
    let expected = if recovered {
        EgressReconnectOutcome::Recovered
    } else {
        EgressReconnectOutcome::Finished(ReconnectOutcome::Reconnected { attempts: 1 })
    };
    assert_eq!(outcome, Some(expected));
    assert_eq!(spy.reads.load(Ordering::SeqCst), 1);
    assert_eq!(spy.stops.load(Ordering::SeqCst), usize::from(!recovered));
    assert_eq!(spy.starts.load(Ordering::SeqCst), usize::from(!recovered));
    assert_eq!(alarm_depth, None);
    assert!(!episode.is_active());
}

#[test]
fn connected_and_draining_at_deadline_retains_the_socket() {
    for depth in [0, 100, 263] {
        check_deadline(
            Ok(TransportStats {
                send_buf_pkts: Some(depth),
                ..Default::default()
            }),
            true,
        );
    }
}

#[test]
fn connected_but_stalled_or_unknown_at_deadline_replaces_the_socket() {
    for depth in [Some(264), Some(300), Some(-1), None] {
        check_deadline(
            Ok(TransportStats {
                send_buf_pkts: depth,
                ..Default::default()
            }),
            false,
        );
    }
}

#[test]
fn broken_or_unreadable_at_deadline_replaces_the_socket() {
    for error in [TransportError::NotConnected, TransportError::Stats(-1)] {
        check_deadline(Err(error), false);
    }
}

#[test]
fn send_failure_without_detector_evidence_still_replaces_the_socket() {
    // Given: a hard send failure, even if a later stats read would look empty.
    let spy = Arc::new(DeadlineTransport {
        snapshot: Ok(TransportStats {
            send_buf_pkts: Some(0),
            ..Default::default()
        }),
        reads: AtomicUsize::new(0),
        starts: AtomicUsize::new(0),
        stops: AtomicUsize::new(0),
    });
    let transport: Arc<dyn Transport> = spy.clone();
    let cfg = TransportConfig::loopback(9000);
    let mut episode = ReconnectEpisode::default();
    episode.begin();
    assert_eq!(episode.poll(0), ReconnectStep::Wait);

    // When: its unchanged retry deadline is due.
    let outcome = ReconnectArm {
        transport: &transport,
        cfg: &cfg,
        episode: &mut episode,
    }
    .poll(1000, &mut None);

    // Then: detector-only cancellation cannot suppress a hard-failure reconnect.
    assert_eq!(
        outcome,
        Some(EgressReconnectOutcome::Finished(
            ReconnectOutcome::Reconnected { attempts: 1 }
        ))
    );
    assert_eq!(spy.reads.load(Ordering::SeqCst), 0);
    assert_eq!(spy.stops.load(Ordering::SeqCst), 1);
    assert_eq!(spy.starts.load(Ordering::SeqCst), 1);
}
