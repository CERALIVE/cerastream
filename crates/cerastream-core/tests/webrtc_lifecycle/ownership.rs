use std::sync::{Arc, Mutex};

use gstreamer_webrtc as gst_webrtc;

use super::*;

const CYCLES: usize = 20;

fn tracked_bridges(consumer: &WebrtcConsumer) -> [Arc<()>; 3] {
    let probes = std::array::from_fn(|_| Arc::new(()));
    let probe = Arc::clone(&probes[0]);
    consumer.on_negotiation_needed(move || {
        let _ = &probe;
    });
    let probe = Arc::clone(&probes[1]);
    consumer.on_local_ice(move |_| {
        let _ = &probe;
    });
    let probe = Arc::clone(&probes[2]);
    consumer.on_ice_state(move |_| {
        let _ = &probe;
    });
    probes
}

#[test]
fn connected_cycles_release_bin_and_signal_captures() {
    if !media_path_available() {
        eprintln!("SKIP: WebRTC media path unavailable");
        return;
    }
    let mut observations = Vec::new();
    for cycle in 0..CYCLES {
        // Given a genuinely connected peer, not merely an emitted offer.
        let mut manager = RemoteSessionManager::new();
        let id = manager.open(StunConfig::default(), 0).unwrap();
        let consumer = WebrtcConsumer::attach(&StunConfig::default()).unwrap();
        let probes = tracked_bridges(&consumer);
        let (tx, rx) = wire_offerer(&consumer);
        let answerer = Answerer::new();
        let outcome = drive_loop(
            &mut manager,
            &id,
            &consumer,
            &tx,
            &rx,
            &answerer,
            Duration::from_secs(10),
        );
        assert!(outcome.connected, "cycle {cycle}: ICE never connected");
        let weak = consumer.webrtcbin().downgrade();
        // When the consumer ends, even a temporary external observer must not
        // keep session callbacks alive until the bin's eventual finalization.
        let observer = consumer.webrtcbin().clone();
        match cycle % 2 {
            0 => consumer.detach(),
            _ => drop(consumer),
        }
        manager.close(&id);
        let retained = probes.map(|probe| Arc::strong_count(&probe) - 1);
        drop(observer);
        drop(answerer);
        // Then neither signal captures nor the bin survive this cycle.
        eprintln!(
            "connected cycle={cycle} handlers={retained:?} bin={}",
            weak.upgrade().is_some()
        );
        observations.push((retained, weak.upgrade().is_some()));
    }
    assert_eq!(observations, vec![([0; 3], false); CYCLES]);
}

#[test]
fn unanswered_cycles_release_bin_and_signal_captures() {
    if !media_path_available() {
        eprintln!("SKIP: WebRTC media path unavailable");
        return;
    }
    let mut observations = Vec::new();
    for cycle in 0..CYCLES {
        // Given an offer that is never answered.
        let consumer = WebrtcConsumer::attach(&StunConfig::default()).unwrap();
        let probes = tracked_bridges(&consumer);
        let (tx, rx) = mpsc::channel();
        request_offer(&consumer, tx);
        assert!(matches!(
            pump_recv(&consumer, &rx, Duration::from_secs(10)),
            Some(Ok(_))
        ));
        let weak = consumer.webrtcbin().downgrade();
        let observer = consumer.webrtcbin().clone();
        // When the client abandons negotiation.
        match cycle % 2 {
            0 => consumer.detach(),
            _ => drop(consumer),
        }
        let retained = probes.map(|probe| Arc::strong_count(&probe) - 1);
        drop(observer);
        // Then all session-owned captures and the bin are released.
        eprintln!(
            "unanswered cycle={cycle} handlers={retained:?} bin={}",
            weak.upgrade().is_some()
        );
        observations.push((retained, weak.upgrade().is_some()));
    }
    assert_eq!(observations, vec![([0; 3], false); CYCLES]);
}

#[test]
fn offer_reaches_the_caller_only_after_webrtcbin_applies_it() {
    if !media_path_available() {
        eprintln!("SKIP: WebRTC media path unavailable");
        return;
    }
    // Given a caller that may tear the consumer down as soon as its offer arrives.
    let consumer = WebrtcConsumer::attach(&StunConfig::default()).unwrap();
    let bin = consumer.webrtcbin().downgrade();
    let (tx, rx) = mpsc::channel();
    warm_up(&consumer, 15);
    consumer.create_offer(move |offer| {
        let applied = bin
            .upgrade()
            .and_then(|bin| {
                bin.property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description")
            })
            .and_then(|local| local.sdp().as_text().ok());
        let _ = tx.send((offer, applied));
    });
    // When the offer reaches the caller.
    let (offer, applied) = pump_recv(&consumer, &rx, Duration::from_secs(10)).expect("offer");
    let offer = offer.expect("webrtcbin applied its offer");
    consumer.detach();
    // Then webrtcbin has already applied it, so that teardown cannot overlap the
    // ICE gathering the local description starts.
    assert_eq!(applied.as_deref(), Some(offer.as_str()));
}

#[test]
fn detach_interrupts_an_unanswered_offer_promise() {
    if !media_path_available() {
        eprintln!("SKIP: WebRTC media path unavailable");
        return;
    }
    // Given the real create-offer action with its producer deliberately stalled.
    // Stop emission before the default handler, retaining the actual Promise
    // passed by production code instead of manufacturing a different callback.
    let consumer = WebrtcConsumer::attach(&StunConfig::default()).unwrap();
    let pending = Arc::new(Mutex::new(None::<gst::Promise>));
    let captured = Arc::clone(&pending);
    let hook = consumer
        .webrtcbin()
        .connect("create-offer", false, move |values| {
            let bin = values[0].get::<gst::Element>().unwrap();
            *captured.lock().unwrap() = Some(values[2].get::<gst::Promise>().unwrap());
            bin.stop_signal_emission_by_name("create-offer");
            None
        });
    let callback = Arc::new(());
    let owned = Arc::clone(&callback);
    consumer.create_offer(move |_| drop(owned));
    consumer.webrtcbin().disconnect(hook);
    let weak = consumer.webrtcbin().downgrade();
    // When detach runs while the promise's producer still retains it.
    consumer.detach();
    let retained_bin = weak.upgrade().is_some();
    let retained_callback = Arc::strong_count(&callback) - 1;
    // Always release the fault fixture, including on a failing baseline.
    let promise = pending.lock().unwrap().take().unwrap();
    if retained_callback != 0 {
        promise.interrupt();
    }
    assert_eq!(promise.wait(), gst::PromiseResult::Interrupted);
    eprintln!("pending promise: bin={retained_bin} callback={retained_callback}");
    // Then cancellation must release the capture without waiting for the producer.
    assert!(
        !retained_bin,
        "pending offer retained webrtcbin after detach"
    );
    assert_eq!(retained_callback, 0, "pending offer retained its callback");
}

#[test]
fn replacing_a_pending_offer_releases_the_previous_callback() {
    if !media_path_available() {
        eprintln!("SKIP: WebRTC media path unavailable");
        return;
    }
    // Given a producer retaining two actual offer promises without replying.
    let consumer = WebrtcConsumer::attach(&StunConfig::default()).unwrap();
    let pending = Arc::new(Mutex::new(Vec::<gst::Promise>::new()));
    let captured = Arc::clone(&pending);
    let hook = consumer
        .webrtcbin()
        .connect("create-offer", false, move |values| {
            let bin = values[0].get::<gst::Element>().unwrap();
            captured
                .lock()
                .unwrap()
                .push(values[2].get::<gst::Promise>().unwrap());
            bin.stop_signal_emission_by_name("create-offer");
            None
        });
    let first = Arc::new(());
    let capture = Arc::clone(&first);
    consumer.create_offer(move |_| drop(capture));
    // When a newer request supersedes the first one.
    let second = Arc::new(());
    let capture = Arc::clone(&second);
    consumer.create_offer(move |_| drop(capture));
    // Then the superseded closure is released while the newest remains pending.
    assert_eq!(Arc::strong_count(&first), 1);
    assert_eq!(Arc::strong_count(&second), 2);
    consumer.webrtcbin().disconnect(hook);
    drop(consumer);
    assert_eq!(Arc::strong_count(&second), 1);
    for promise in pending.lock().unwrap().drain(..) {
        assert_eq!(promise.wait(), gst::PromiseResult::Interrupted);
    }
}
