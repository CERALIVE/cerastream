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
    pacing: Option<std::sync::mpsc::SyncSender<std::sync::mpsc::Sender<()>>>,
}

impl SimulatedTransport {
    fn new(stats: TransportStats) -> Self {
        Self {
            stats: Mutex::new(stats),
            floors: Mutex::default(),
            pacing: None,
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

    fn set_input_rate_floor(&self, kbps: u32) {
        self.floors.lock().push(kbps);
        if let Some(pacing) = &self.pacing {
            let (resume, wait) = std::sync::mpsc::channel();
            pacing.send(resume).unwrap();
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
        }
    }

    fn stop(&self) {}
}

/// The distinct consecutive values.
fn changes(ticks: &[u32]) -> Vec<u32> {
    let mut changes = ticks.to_vec();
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
fn bitrate_uses_the_session_latency_and_media_bytes_per_packet() {
    use crate::engine::{Engine, Session};

    gst::init().unwrap();
    let engine = Engine::new(Config::default(), cerastream_hal::HardwareKind::Generic);
    let first_target = |cfg, rtt_ms, queued| {
        let (pacing, paused) = std::sync::mpsc::sync_channel(0);
        let mut transport = SimulatedTransport::new(TransportStats {
            rtt_ms,
            send_buf_pkts: Some(queued),
            send_rate_mbps: 4.0,
            ..TransportStats::default()
        });
        transport.pacing = Some(pacing);
        let transport = Arc::new(transport);
        let mut session = Session::fake(transport.clone());
        session.transport_cfg = cfg;
        engine.spawn_threads(&mut session, BalancerAlgorithm::Adaptive);

        let resume = paused.recv_timeout(Duration::from_secs(3)).unwrap();
        session.bitrate_stop.store(true, Ordering::Release);
        transport.stats.lock().send_buf_pkts = Some(0);
        resume.send(()).unwrap();
        session.teardown();
        let target = transport.floors.lock()[0];
        target
    };

    let full = TransportConfig::loopback(9_000);
    let long = full.clone().with_latency_ms(4_000);
    let capped = long.clone().with_latency_max_ms(300);
    let fec = full
        .clone()
        .with_fec("fec,cols:10,rows:5")
        .with_receiver_supports_fec(true);
    // RTT crosses a third of the capped latency only. At the default latency
    // 20 queued packets exceed the first buffer limit only with full packets.
    assert!(first_target(full.clone(), 20.0, 20) < 6_000);
    assert_eq!(
        [
            first_target(long, 700.0, 0),
            first_target(capped, 150.0, 0),
            first_target(full.reduced_packet_size(), 20.0, 20),
            first_target(fec, 20.0, 20),
        ],
        [6_000, 500, 6_000, 6_000]
    );

    // RIST has no SRT latency and reports zero RTT.
    engine.cfg.lock().srt.relay_protocol = cerastream_core::config::RelayProtocol::Rist;
    let rist = TransportConfig::loopback(9_000).with_latency_ms(0);
    assert_eq!(first_target(rist, 0.0, 0), 6_000);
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

/// A live change goes on with the connection, and libsrt counts losses per connection.
#[test]
fn losses_from_before_this_session_do_not_lower_its_bitrate() {
    let transport = Arc::new(SimulatedTransport::new(TransportStats {
        rtt_ms: 20.0,
        send_buf_pkts: Some(0),
        send_rate_mbps: 6.0,
        pkt_send_loss: Some(5_000),
        peer_feedback_packets: Some(2_000),
    }));
    let bounds = Arc::new(LiveBitrateBounds::new(BitrateBounds::new(1_000, 6_000)));

    let applied = run_loop(
        BalancerAlgorithm::Adaptive,
        Arc::clone(&transport),
        bounds,
        |values| {
            if values.len() == 100 {
                transport.stats.lock().pkt_send_loss = Some(5_500);
            }
            values.len() == 200
        },
    );

    assert_eq!(changes(&applied[..100]), [6_000]);
    assert!(*applied.last().unwrap() < 6_000, "a new loss still counts");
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

    // Then: the floor took every step in the target's own tick. After the cut
    // libsrt paces at 1.2 x the cut target, as it did before the floor existed, not
    // at 1.2 x the Start's ceiling with the difference left to retransmission
    // bursts.
    let floors = transport.floors.lock().clone();
    assert_eq!(floors, applied);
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
    assert_eq!(changes(&applied), [6_000, 4_000, 300, 6_000]);
    assert_eq!(*transport.floors.lock(), applied);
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
        |_| {},
        runner,
        bounds,
        None,
        Instant::now(),
        Arc::clone(&stop),
    );

    applied
}

#[test]
fn live_ceiling_edits_preserve_backoff() {
    for algorithm in [BalancerAlgorithm::Adaptive, BalancerAlgorithm::Aimd] {
        let mut stats = pressure();
        stats.rtt_ms = 700.0;
        let transport = Arc::new(SimulatedTransport::new(stats));
        let bounds = Arc::new(LiveBitrateBounds::new(BitrateBounds::new(300, 6_000)));
        let applied = run_loop(
            algorithm,
            Arc::clone(&transport),
            Arc::clone(&bounds),
            |values| {
                match values.len() {
                    1 => {
                        // RTT has fallen, but the queue is still full. Lower the cap
                        // while the first decrease is still in effect.
                        transport.stats.lock().rtt_ms = 300.0;
                        bounds.set(BitrateBounds::new(300, 4_000));
                    }
                    2 => bounds.set(BitrateBounds::new(300, 8_000)),
                    3 => bounds.set(BitrateBounds::new(1_250, 8_000)),
                    _ => {}
                }
                values.len() == 4
            },
        );
        assert_eq!(applied, [300, 300, 300, 1_250], "{algorithm:?}");
        assert_eq!(*transport.floors.lock(), applied);
    }
}

#[test]
fn restoring_the_ceiling_between_ticks_keeps_the_intervening_clamp() {
    use crate::engine::{Engine, Session};
    use cerastream_ipc::messages::SetBitrateParams;

    gst::init().unwrap();
    for algorithm in [BalancerAlgorithm::Adaptive, BalancerAlgorithm::Aimd] {
        let (pacing, paused) = std::sync::mpsc::sync_channel(0);
        let mut transport = SimulatedTransport::new(pressure());
        transport.pacing = Some(pacing);
        let transport = Arc::new(transport);
        let engine = Engine::new(Config::default(), cerastream_hal::HardwareKind::Generic);
        let session = Session::fake(transport.clone());
        let encoder = session.encoder.clone().unwrap();
        let property = session.bitrate_property;
        encoder.set_property(property, 6_000_u32);
        let bounds = session.bounds.clone();
        engine.inner.lock().session = Some(session);
        let handle = thread::spawn(move || {
            run_loop(algorithm, transport, bounds, |values| values.len() == 2)
        });
        let resume = paused.recv_timeout(Duration::from_secs(3)).unwrap();
        for max_bitrate in [1_000, 6_000] {
            engine
                .set_bitrate_impl(&SetBitrateParams { max_bitrate })
                .unwrap();
        }
        assert_eq!(encoder.property::<u32>(property), 1_000);
        resume.send(()).unwrap();
        paused
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .send(())
            .unwrap();
        let applied = handle.join().unwrap();
        assert!(applied[0] > 1_000);
        assert_eq!(applied[1], 1_000, "{algorithm:?}");
    }
}

#[test]
fn only_temporary_standby_restarts_the_controller_at_the_ceiling() {
    for standby in [false, true] {
        let transport = Arc::new(SimulatedTransport::new(TransportStats {
            rtt_ms: 40.0,
            send_buf_pkts: Some(1),
            send_rate_mbps: 6.0,
            pkt_send_loss: Some(0),
            peer_feedback_packets: None,
        }));
        let bounds = Arc::new(LiveBitrateBounds::new(BitrateBounds::new(300, 6_000)));
        let applied = run_loop(
            BalancerAlgorithm::Adaptive,
            transport,
            Arc::clone(&bounds),
            |values| {
                match values.len() {
                    1 if standby => bounds.standby(300, 6_000),
                    1 => bounds.set(BitrateBounds::new(300, 300)),
                    2 => bounds.set(BitrateBounds::new(300, 6_000)),
                    _ => {}
                }
                values.len() == 3
            },
        );
        assert_eq!(applied[1], 300);
        if standby {
            assert!(applied[2] >= 5_000);
        } else {
            assert_eq!(applied[2], 300);
        }
    }
}

#[test]
fn a_delayed_pacing_call_cannot_publish_an_old_ceiling_after_an_edit() {
    check_published_ceiling(false);
}

#[test]
fn standby_ticks_report_the_edited_ceiling_not_the_temporary_floor() {
    check_published_ceiling(true);
}

fn check_published_ceiling(standby: bool) {
    use crate::engine::{Engine, Session};
    use cerastream_ipc::messages::SetBitrateParams;

    gst::init().unwrap();
    let (pacing, paused) = std::sync::mpsc::sync_channel(0);
    let mut transport = SimulatedTransport::new(pressure());
    transport.pacing = Some(pacing);
    let transport: Arc<dyn Transport> = Arc::new(transport);
    let engine = Engine::new(Config::default(), cerastream_hal::HardwareKind::Generic);
    let mut session = Session::fake(transport.clone());
    if standby {
        session.enter_standby_bitrate_floor();
    }
    let bounds = session.bounds.clone();
    engine.inner.lock().session = Some(session);
    let bus = EventBus::new();
    let mut events = bus.subscribe();
    engine.set_bus(bus.clone());
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let cfg = bitrate_config(&Config::default(), 500, 6_000, BalancerAlgorithm::Fixed);
    let runner = BalancerRunner::new(&cfg, None, 2_000, PAYLOAD_FULL as i32).unwrap();
    let handle = thread::spawn(move || {
        bitrate_loop(
            transport,
            |_| Ok(()),
            |_| {},
            runner,
            bounds,
            Some(bus),
            Instant::now(),
            stopping,
        );
    });

    // Hold each pacing call across an actual command. The periodic event
    // must describe the latest committed limit regardless of which tick fires.
    let mut limit = 6_000;
    let mut periodic = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !periodic {
        assert!(Instant::now() < deadline, "no periodic bitrate update");
        let resume = paused.recv_timeout(Duration::from_secs(3)).unwrap();
        while let Ok(event) = events.try_recv() {
            match event.params {
                Event::SrtStats { .. } => {
                    let Event::Bitrate {
                        current_bitrate,
                        max_bitrate,
                        ..
                    } = events.try_recv().unwrap().params
                    else {
                        panic!("missing periodic bitrate event");
                    };
                    assert_eq!(max_bitrate, limit);
                    if standby {
                        assert_eq!(current_bitrate, 500);
                    }
                    periodic = true;
                }
                Event::Bitrate { max_bitrate, .. } => assert_eq!(max_bitrate, limit),
                _ => {}
            }
        }
        limit = if standby || limit == 6_000 {
            4_000
        } else {
            6_000
        };
        engine
            .set_bitrate_impl(&SetBitrateParams { max_bitrate: limit })
            .unwrap();
        stop.store(periodic, Ordering::Release);
        resume.send(()).unwrap();
    }
    handle.join().unwrap();
}
