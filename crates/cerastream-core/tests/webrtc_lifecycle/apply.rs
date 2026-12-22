use std::sync::{Arc, Mutex};

use super::*;
use cerastream_testkit::skip;

/// Stop `set-local-description` before `webrtcbin` acts on it and hand the
/// production apply promise to `answer` instead.
fn intercept_apply<F>(consumer: &WebrtcConsumer, answer: F)
where
    F: Fn(gst::Promise) + Send + Sync + 'static,
{
    consumer
        .webrtcbin()
        .connect("set-local-description", false, move |values| {
            let bin = values[0].get::<gst::Element>().unwrap();
            bin.stop_signal_emission_by_name("set-local-description");
            answer(values[2].get::<gst::Promise>().unwrap());
            None
        });
}

fn reject(promise: gst::Promise) {
    let error = gst::glib::Error::new(gst::CoreError::Failed, "local description rejected");
    promise.reply(Some(
        gst::Structure::builder("application/x-gst-promise")
            .field("error", error)
            .build(),
    ));
}

#[test]
fn an_unapplied_offer_reports_failure_instead_of_its_sdp() {
    if !media_path_available() {
        skip!("WebRTC media path unavailable");
        return;
    }
    for (case, answer) in [
        ("error reply", reject as fn(gst::Promise)),
        ("dropped unanswered", drop),
    ] {
        // Given webrtcbin rejects the apply, or drops it without any reply.
        let consumer = WebrtcConsumer::attach(&StunConfig::default()).unwrap();
        intercept_apply(&consumer, answer);
        let (tx, rx) = mpsc::channel();
        // When the offer is requested.
        request_offer(&consumer, tx);
        let outcome = pump_recv(&consumer, &rx, Duration::from_secs(10));
        // Then the caller gets the failure, never the SDP, and teardown is immediate.
        assert_eq!(outcome, Some(Err(OfferFailure::NotApplied)), "{case}");
        let bin = consumer.webrtcbin().downgrade();
        consumer.detach();
        assert!(
            bin.upgrade().is_none(),
            "{case}: graph released at teardown"
        );
    }
}

#[test]
fn a_never_answered_apply_releases_teardown_and_quarantines_the_graph() {
    if !media_path_available() {
        skip!("WebRTC media path unavailable");
        return;
    }
    // Given an apply webrtcbin never answers.
    let consumer = WebrtcConsumer::attach(&StunConfig::default()).unwrap();
    let (held_tx, held) = mpsc::channel();
    intercept_apply(&consumer, move |promise| {
        let _ = held_tx.send(promise);
    });
    let (tx, offers) = mpsc::channel();
    request_offer(&consumer, tx);
    let apply = pump_recv(&consumer, &held, Duration::from_secs(10)).expect("apply requested");
    let pipeline = consumer.pipeline().clone();
    // When the consumer is torn down.
    consumer.detach();
    // Then teardown returns without bringing the graph to NULL under the apply.
    assert_eq!(pipeline.current_state(), gst::State::Playing);
    assert_eq!(offers.try_recv(), Err(mpsc::TryRecvError::Empty));
    // And once the apply settles, the quarantined graph reaches NULL and is freed.
    let (gone_tx, gone) = mpsc::channel();
    let _notify = pipeline.add_weak_ref_notify(move || {
        let _ = gone_tx.send(());
    });
    drop(pipeline);
    apply.interrupt();
    assert_eq!(
        offers.recv_timeout(Duration::from_secs(10)),
        Ok(Err(OfferFailure::NotApplied))
    );
    gone.recv_timeout(Duration::from_secs(10))
        .expect("quarantined graph released once its apply settled");
}

#[test]
fn teardown_never_closes_ice_while_the_apply_emits_host_candidates() {
    if !media_path_available() {
        skip!("WebRTC media path unavailable");
        return;
    }
    // Given an offer apply parked inside its host-candidate emission: the window
    // in which webrtcbin 1.28's ICE close made GStreamer 1.28.0-1.28.7 free
    // uninitialized credentials (the CI `double free or corruption` abort).
    let consumer = WebrtcConsumer::attach(&StunConfig::default()).unwrap();
    let agent = consumer
        .webrtcbin()
        .property::<gst::glib::Object>("ice-agent")
        .property::<gst::glib::Object>("agent");
    let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let (parked_tx, parked) = mpsc::channel();
    let (release_tx, release) = mpsc::channel();
    let (parked_tx, release) = (Mutex::new(Some(parked_tx)), Mutex::new(release));
    let log = Arc::clone(&events);
    agent.connect("new-candidate-full", false, move |_| {
        log.lock().unwrap().push("candidate");
        let first = parked_tx.lock().unwrap().take();
        if let Some(parked_tx) = first {
            let _ = parked_tx.send(());
            let by = release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
            log.lock()
                .unwrap()
                .push(by.unwrap_or("released by its 10 s safety bound"));
        }
        None
    });
    let (closed_tx, closed) = mpsc::channel();
    let ice_close = release_tx.clone();
    let log = Arc::clone(&events);
    agent.connect("streams-removed", false, move |_| {
        log.lock().unwrap().push("ICE closed");
        let _ = ice_close.send("released by the ICE close");
        let _ = closed_tx.send(());
        None
    });
    let (tx, _offers) = mpsc::channel();
    request_offer(&consumer, tx);
    pump_recv(&consumer, &parked, Duration::from_secs(10))
        .expect("apply parked after its first host candidate");
    // When the consumer is torn down while that apply is still running.
    consumer.detach();
    let _ = release_tx.send("released after teardown returned");
    closed
        .recv_timeout(Duration::from_secs(10))
        .expect("quarantined graph reaches NULL once the apply settles");
    // Then teardown returned without waiting on the apply, and ICE closed only
    // after the apply's last host candidate.
    let events = events.lock().unwrap();
    assert_eq!(events[1], "released after teardown returned", "{events:?}");
    let close = events.iter().position(|event| *event == "ICE closed");
    assert!(
        close.is_some_and(|close| !events[close..].contains(&"candidate")),
        "{events:?}"
    );
}
