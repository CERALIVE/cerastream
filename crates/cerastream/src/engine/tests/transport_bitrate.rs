use super::*;
use crate::engine::bitrate_bounds::{BitrateBounds, STANDBY_BITRATE_FLOOR_KBPS};
use crate::engine::encode::set_encoder_bitrate;
use cerastream_hal::BitrateUnit;
use cerastream_transport::{TransportConfig, TransportError, TransportStats, PAYLOAD_FULL};

/// A local socket whose congestion the test sets, and which records every SRT
/// pacing floor the loop hands it.
struct SimulatedTransport {
    stats: Mutex<TransportStats>,
    floors: Mutex<Vec<u32>>,
    /// Refuse every floor, as a socket that broke under a live update does.
    refuses_floors: bool,
}

impl SimulatedTransport {
    fn new(stats: TransportStats) -> Self {
        Self {
            stats: Mutex::new(stats),
            floors: Mutex::default(),
            refuses_floors: false,
        }
    }
}

fn pressure() -> TransportStats {
    TransportStats {
        rtt_ms: 300.0,
        send_buf_pkts: Some(1_000),
        send_rate_mbps: 2.0,
        pkt_send_loss: Some(0),
        peer_feedback_packets: Some(1_000),
    }
}

impl Transport for SimulatedTransport {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }

    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        Ok(payload.len())
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(self.stats.lock().clone())
    }

    fn set_input_rate_floor(&self, kbps: u32) -> Result<(), TransportError> {
        self.floors.lock().push(kbps);
        if self.refuses_floors {
            return Err(TransportError::Property("socket closed".to_string()));
        }
        Ok(())
    }

    fn stop(&self) {}
}

/// The distinct consecutive targets: what a floor that follows the target gets.
fn target_changes(applied: &[u32]) -> Vec<u32> {
    let mut changes = applied.to_vec();
    changes.dedup();
    changes
}

#[test]
fn resolved_encoder_bitrate_property_writes_the_real_encoder() {
    gst::init().unwrap();
    let encoder = gst::ElementFactory::make("x264enc").build().unwrap();
    let property = crate::engine::encode::encoder_bitrate_property(
        PlatformPlan::new(cerastream_hal::HardwareKind::Generic),
        cerastream_core::graph::VideoCodec::H264,
    );

    set_encoder_bitrate(&encoder, property, BitrateUnit::KilobitsPerSecond, 2_550)
        .expect("the resolved bitrate property must be writable");

    assert_eq!(encoder.property::<u32>("bitrate"), 2_550);
}

#[test]
fn encoder_bitrate_falls_when_transport_pressure_is_sustained() {
    // Given: the real adaptive runner and encoder, with a congested local socket.
    let transport = Arc::new(SimulatedTransport::new(pressure()));
    let bounds = Arc::new(LiveBitrateBounds::new(BitrateBounds::new(1_000, 6_000)));

    // When: production's 20 ms loop consumes 100 transport snapshots.
    let applied = run_loop(BalancerAlgorithm::Adaptive, transport, bounds, |values| {
        values.len() == 100
    });

    // Then: pressure lowers the encoder without crossing either configured bound.
    let final_kbps = applied.last().unwrap();
    eprintln!("sustained transport pressure: 6000 -> {final_kbps} kbps");
    assert!(
        *final_kbps < 6_000,
        "transport pressure never lowered the encoder"
    );
    assert!(applied.iter().all(|kbps| (1_000..=6_000).contains(kbps)));
}

#[test]
fn encoder_bitrate_recovers_when_transport_pressure_clears() {
    // Given: the same session experiences pressure, then a drained send buffer.
    let transport = Arc::new(SimulatedTransport::new(pressure()));
    let bounds = Arc::new(LiveBitrateBounds::new(BitrateBounds::new(1_000, 6_000)));

    // When: the running controller gets 100 pressured samples then 200 healthy ones.
    let applied = run_loop(
        BalancerAlgorithm::Adaptive,
        Arc::clone(&transport),
        bounds,
        |values| {
            if values.len() == 100 {
                *transport.stats.lock() = TransportStats {
                    rtt_ms: 20.0,
                    send_buf_pkts: Some(0),
                    send_rate_mbps: 6.0,
                    pkt_send_loss: Some(0),
                    peer_feedback_packets: Some(2_000),
                };
            }
            values.len() == 300
        },
    );

    // Then: the real encoder recovers upward without a restart or bounds reset.
    let pressured = applied[99];
    let recovered = applied.last().unwrap();
    eprintln!("transport recovery: {pressured} -> {recovered} kbps");
    assert!(pressured < 6_000, "pressure phase did not lower bitrate");
    assert!(*recovered > pressured, "encoder never recovered upward");
    assert!(applied.iter().all(|kbps| (1_000..=6_000).contains(kbps)));
}

#[test]
fn encoder_bitrate_honors_live_bounds_under_transport_pressure() {
    // Given: pressure is driving an adaptive session with a 1000..6000 Kbps range.
    let transport = Arc::new(SimulatedTransport::new(pressure()));
    let bounds = Arc::new(LiveBitrateBounds::new(BitrateBounds::new(1_000, 6_000)));

    // When: one atomic update installs a non-round floor and a lower ceiling.
    let applied = run_loop(
        BalancerAlgorithm::Adaptive,
        transport,
        Arc::clone(&bounds),
        |values| {
            if values.len() == 50 {
                bounds.set(BitrateBounds::new(2_550, 4_050));
            }
            values.len() == 150
        },
    );

    // Then: every subsequent encoder write respects the complete new pair.
    assert!(applied[50..]
        .iter()
        .all(|kbps| (2_550..=4_050).contains(kbps)));
    assert_eq!(*applied.last().unwrap(), 2_550);
}

#[test]
fn srt_pacing_floor_follows_the_adaptive_target_down() {
    // Given: the adaptive controller on a congested bond.
    let transport = Arc::new(SimulatedTransport::new(pressure()));
    let bounds = Arc::new(LiveBitrateBounds::new(BitrateBounds::new(1_000, 6_000)));

    // When: pressure steps the encoder down over 100 ticks.
    let applied = run_loop(
        BalancerAlgorithm::Adaptive,
        Arc::clone(&transport),
        bounds,
        |values| values.len() == 100,
    );

    // Then: the floor took every step with the target. After the cut libsrt paces
    // at 1.2 x the cut target, as it did before the floor existed, not at 1.2 x
    // the Start's ceiling with the difference left to retransmission bursts.
    let floors = transport.floors.lock().clone();
    assert_eq!(floors, target_changes(&applied));
    assert!(
        *floors.last().unwrap() < 6_000,
        "the floor never followed the controller's cut: {floors:?}"
    );
}

#[test]
fn srt_pacing_floor_tracks_the_ceiling_and_standby_with_adaptive_off() {
    // Given: the fixed balancer (adaptive off), which ignores the congestion.
    let transport = Arc::new(SimulatedTransport::new(pressure()));
    let standby = STANDBY_BITRATE_FLOOR_KBPS;
    let bounds = Arc::new(LiveBitrateBounds::new(BitrateBounds::new(standby, 6_000)));

    // When: a live max-bitrate change, standby's clamp, then standby's exit.
    let applied = run_loop(
        BalancerAlgorithm::Fixed,
        Arc::clone(&transport),
        Arc::clone(&bounds),
        |values| {
            match values.len() {
                50 => bounds.set(BitrateBounds::new(standby, 4_000)),
                100 => bounds.set(BitrateBounds::new(standby, standby)),
                150 => bounds.set(BitrateBounds::new(standby, 6_000)),
                _ => {}
            }
            values.len() == 200
        },
    );

    // Then: the floor is the ceiling at Live and moves only with the target.
    assert_eq!(target_changes(&applied), [6_000, 4_000, 300, 6_000]);
    assert_eq!(*transport.floors.lock(), [6_000, 4_000, 300, 6_000]);
}

#[test]
fn a_refused_srt_pacing_floor_never_stops_bitrate_control() {
    // Given: a socket that refuses every live floor update.
    let transport = Arc::new(SimulatedTransport {
        refuses_floors: true,
        ..SimulatedTransport::new(pressure())
    });
    let bounds = Arc::new(LiveBitrateBounds::new(BitrateBounds::new(1_000, 6_000)));

    // When: pressure keeps the controller moving for 100 ticks.
    let applied = run_loop(
        BalancerAlgorithm::Adaptive,
        Arc::clone(&transport),
        bounds,
        |values| values.len() == 100,
    );

    // Then: every tick still drove the encoder down, and each refused target was
    // offered once (the transport keeps it for its next connect), not every 20 ms.
    assert_eq!(
        applied.len(),
        100,
        "a refused floor stopped bitrate control"
    );
    assert!(*applied.last().unwrap() < 6_000);
    assert_eq!(*transport.floors.lock(), target_changes(&applied));
}

/// Production's loop with the real runner and an `x264enc`, both started at the
/// bounds the test installs, exactly as `spawn_threads` seeds them.
fn run_loop(
    algorithm: BalancerAlgorithm,
    transport: Arc<SimulatedTransport>,
    bounds: Arc<LiveBitrateBounds>,
    mut finished: impl FnMut(&[u32]) -> bool,
) -> Vec<u32> {
    gst::init().unwrap();
    let start = bounds.get();
    let encoder = gst::ElementFactory::make("x264enc")
        .property("bitrate", start.max_kbps)
        .build()
        .unwrap();
    let cfg = bitrate_config(
        &Config::default(),
        start.min_kbps,
        start.max_kbps,
        algorithm,
    );
    let runner = BalancerRunner::new(&cfg, None, 2_000, PAYLOAD_FULL as i32).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let mut applied = Vec::new();

    bitrate_loop(
        transport,
        |kbps| {
            set_encoder_bitrate(&encoder, "bitrate", BitrateUnit::KilobitsPerSecond, kbps)?;
            applied.push(encoder.property::<u32>("bitrate"));
            if finished(&applied) {
                stop.store(true, Ordering::Release);
            }
            Ok(())
        },
        runner,
        bounds,
        None,
        Instant::now(),
        Arc::clone(&stop),
    );

    applied
}
