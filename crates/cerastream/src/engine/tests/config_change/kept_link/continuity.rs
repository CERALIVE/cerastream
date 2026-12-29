use super::*;
use crate::engine::{TS_DISCONTINUITY_BIT, TS_PACKET_LEN};
use cerastream_ipc::events::FailoverRatePolicy;

type Packet = [u8; TS_PACKET_LEN];

fn pid(packet: &Packet) -> u16 {
    u16::from_be_bytes([packet[1] & 31, packet[2]])
}

// The retiring mux's tap runs through EOS. Locate that whole suffix on the
// listener independently of the counters being tested, not by a clock reset.
fn boundary(wire: &[Packet], sent: &[u8], graph: &str) -> usize {
    let (tail, rest) = sent.as_chunks::<TS_PACKET_LEN>();
    assert!(rest.is_empty() && !tail.is_empty());
    let mut matches = wire.windows(tail.len()).enumerate().filter(|(_, window)| {
        window
            .iter()
            .zip(tail)
            .all(|(a, b)| a[..3] == b[..3] && a[3] & 0xf0 == b[3] & 0xf0 && a[4..] == b[4..])
    });
    let (start, received) = matches.next().unwrap_or_else(|| {
        let (at, matched) = (0..wire.len())
            .map(|i| (i, wire[i..].iter().zip(tail).take_while(|(a, b)| a == b).count()))
            .max_by_key(|&(_, n)| n)
            .unwrap();
        panic!(
            "{graph}: incomplete mux tail at TS {at}, matched {matched}/{} of {} received, next {:?} vs {:?}",
            tail.len(), wire.len(), wire.get(at + matched).map(|p| &p[..6]), &tail[matched][..6]
        );
    });
    assert!(matches.next().is_none(), "ambiguous mux tail");
    assert!(received == tail, "{graph}: tap differs from wire");
    eprintln!("{graph}: exact TS [{start},{})", start + tail.len());
    start + tail.len()
}

fn capture(engine: &Engine, receiver: &Receiver, size: &str, fps: f64) -> Arc<Mutex<Vec<u8>>> {
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert_eq!(session.active_profile, "generic_test_pattern");
        assert_eq!(session.encode_codec, "h264");
        assert_eq!(session.encode_resolution, size);
        assert_eq!(session.encode_framerate, fps);
        eprintln!("graph {} {size} {fps} fps", session.session_id);
    }
    let sent = tap(engine);
    assert!(receiver.wait(|_| {
        let bytes = sent.lock();
        bytes.len() >= 40 * 7 * TS_PACKET_LEN
            && bytes
                .as_chunks::<TS_PACKET_LEN>()
                .0
                .iter()
                .filter(|p| pid(p) == 0)
                .count()
                >= 4
    }));
    sent
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retained_mux_keeps_each_pid_continuous_across_adapt_and_apply() {
    let receiver = Receiver::listen();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let mut params = start_params();
    params.srt.port = receiver.port;
    params.resolution = Some("1920x1080".into());
    params.framerate = Some(30.0);
    params.failover_rate_policy = Some(FailoverRatePolicy::Adapt);
    engine.start(params.clone()).await.unwrap();
    let first = capture(&engine, &receiver, "1920x1080", 30.0);
    engine.known_good_tick();

    params.resolution = Some("1280x720".into());
    Engine::request_internal_transition(&mut engine.inner.lock(), TransitionKind::Adapt, params);
    assert!(engine.internal_transition_tick(&tokio::runtime::Handle::current()));
    crate::engine::internal_transition_tests::wait_for_recovery_job(&engine).await;
    let second = capture(&engine, &receiver, "1280x720", 30.0);

    // The pattern has no backup camera to limit the original 1080p intent.
    let change = engine
        .change_config(ChangeConfigParams {
            framerate: Some(25.0),
            ..delta_720p()
        })
        .await
        .unwrap();
    assert_eq!(change.phase, ConfigChangePhase::Applied, "{change:?}");
    let from = receiver.got.0.lock().bytes.len();
    let third = capture(&engine, &receiver, "1280x720", 25.0);
    let sample = third.lock().clone();
    assert!(receiver.wait(|got| got.bytes.len() >= from + sample.len()));
    // Bytes still in flight from the second graph can satisfy the length
    // check before the last packet of the third graph's sample arrives.
    let arrived = |got: &Got| position(&got.bytes[from..], &sample).is_some();
    eprintln!(
        "third complete at size fence: {}",
        arrived(&receiver.got.0.lock())
    );
    assert!(receiver.wait(arrived), "third sample missing before Stop");
    assert_eq!(receiver.got.0.lock().callers, ["caller-added"]);
    engine.stop(None).await.unwrap();
    receiver.expect_closed();

    let got = receiver.got.0.lock();
    let (wire, rest) = got.bytes.as_chunks::<TS_PACKET_LEN>();
    assert!(rest.is_empty());
    let adapt = boundary(wire, &first.lock(), "start");
    let apply = boundary(wire, &second.lock(), "adapt");
    let after = boundary(wire, &sample, "apply");
    assert!(adapt < apply && apply <= after - sample.len() / TS_PACKET_LEN);
    eprintln!(
        "TS boundaries adapt={adapt} apply={apply} end={}",
        wire.len()
    );
    check_counters(wire, adapt, apply);
}

fn check_counters(wire: &[Packet], adapt: usize, apply: usize) {
    let mut breaks = Vec::new();
    let mut last = std::collections::BTreeMap::new();
    let mut wraps = 0;
    let mut adaptation_only = 0;
    for (start, end) in [(0, adapt), (adapt, apply), (apply, wire.len())] {
        let mut payloads = std::collections::BTreeSet::new();
        for (i, p) in wire.iter().enumerate().take(end).skip(start) {
            assert_eq!(p[0], 0x47);
            assert_eq!(p[1] & 0x80, 0, "transport error at {i}");
            let id = pid(p);
            if id == 0x1fff {
                continue;
            }
            let afc = p[3] & 0x30;
            assert_ne!(afc, 0);
            if afc & 0x20 != 0 && p[4] != 0 {
                assert_eq!(p[5] & TS_DISCONTINUITY_BIT, 0, "unexpected gap at {i}");
            }
            let payload = afc & 0x10 != 0;
            let first = payload && payloads.insert(id);
            adaptation_only += usize::from(!payload);
            if let Some(prev) = last.insert(id, i) {
                let old = wire[prev][3] & 15;
                let expected = (old + u8::from(payload)) & 15;
                let actual = p[3] & 15;
                if first || actual != expected {
                    eprintln!(
                        "PID {id:#06x} TS {prev}->{i} {:02x?}->{:02x?} expected={expected} actual={actual}",
                        &wire[prev][..6], &p[..6]
                    );
                }
                wraps += usize::from(payload && old == 15 && actual == 0);
                if actual != expected {
                    breaks.push((id, i, expected, actual));
                }
            }
        }
        // Single-program fixture: PAT, PMT, H.264 and silent AAC.
        assert_eq!(payloads, [0, 32, 65, 66].into());
    }
    eprintln!("wraps={wraps} adaptation_only={adaptation_only}");
    assert!(wraps > 0);
    assert!(breaks.is_empty(), "PID, TS, expected, received: {breaks:?}");
}
