use super::*;
use crate::engine::tests::attempt_start::prepared_start;

#[path = "listing_wait.rs"]
mod listing_wait;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    First,
    Persistent,
    Busy,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_retry_cannot_open_after_the_probe_deadline() {
    use crate::engine::capture_rebind::START_PROBE_TIMEOUT;
    use crate::engine::mic_routes::CaptureRelease;

    if !in_own_process(
        module_path!(),
        "queued_retry_cannot_open_after_the_probe_deadline",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let mut engine = engine_with(&fixture, vec![a]);
    // Use the guarded worker as a verified microphone graph does.
    let graph_end = Instant::now() + Duration::from_secs(8);
    let owner = Arc::new(CaptureRelease::building(graph_end, None));
    engine.kept_capture = Arc::clone(&owner);
    let (sent, mut payload) = tokio::sync::oneshot::channel();
    let (observed, resumed) = std::sync::mpsc::channel();
    let (armed, deadline) = std::sync::mpsc::channel();
    {
        let mut bus = BUS.lock();
        let bus = bus.as_mut().unwrap();
        bus.first_payload = Some(sent);
        bus.fault = Some(Fault::First);
        bus.on_open = Some(Box::new(move || {
            // The first open is already inside the original probe window.
            let after = Instant::now() + START_PROBE_TIMEOUT + Duration::from_millis(10);
            *owner.defer_next_transition.lock() = Some((after, observed));
            armed.send(after).unwrap();
        }));
    }
    let engine = Arc::new(engine);
    let reply = prepared_start(Arc::clone(&engine), picked_params()).await;
    engine
        .teardown_bounded(Duration::from_secs(10))
        .await
        .unwrap();
    let at = resumed.try_recv().expect("the retry reached the worker");
    assert!((deadline.try_recv().unwrap()..graph_end).contains(&at));
    assert_eq!(opened_ports(), [Some("5-1")], "{reply}");
    assert_eq!(
        reply["error"]["data"]["capture_causes"],
        serde_json::json!([{"device": A, "cause": CaptureCause::NegotiationFailed}]),
        "{reply}"
    );
    assert!(matches!(
        payload.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_retry_spends_only_the_remaining_probe_time() {
    if !in_own_process(
        module_path!(),
        "silent_retry_spends_only_the_remaining_probe_time",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let engine = Arc::new(engine_with(&fixture, vec![a]));
    let (began, start) = std::sync::mpsc::channel();
    let (ended, finish) = std::sync::mpsc::channel();
    {
        let mut bus = BUS.lock();
        let bus = bus.as_mut().unwrap();
        bus.fault = Some(Fault::First);
        bus.on_open = Some(Box::new(move || {
            began.send(Instant::now()).unwrap();
            // Spend part of the budget inside the first native open.
            std::thread::sleep(Duration::from_secs(1));
            BUS.lock().as_mut().unwrap().silence_next_decoder = true;
        }));
    }
    on_close(1, move || ended.send(Instant::now()).unwrap());
    let reply = prepared_start(Arc::clone(&engine), picked_params()).await;
    assert_eq!(
        reply["error"]["data"]["capture_causes"],
        serde_json::json!([{"device": A, "cause": CaptureCause::NoSignal}]),
        "{reply}"
    );
    assert_eq!(opened_ports(), [Some("5-1"); 2]);
    let elapsed = finish
        .try_recv()
        .unwrap()
        .duration_since(start.try_recv().unwrap());
    assert!(
        (Duration::from_millis(1750)..Duration::from_millis(2750)).contains(&elapsed),
        "{elapsed:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_during_the_failed_open_prevents_a_retry() {
    if !in_own_process(
        module_path!(),
        "cancellation_during_the_failed_open_prevents_a_retry",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let engine = Arc::new(engine_with(&fixture, vec![a]));
    {
        let mut bus = BUS.lock();
        let bus = bus.as_mut().unwrap();
        bus.fault = Some(Fault::First);
        let engine = Arc::clone(&engine);
        bus.on_open = Some(Box::new(move || {
            engine
                .inner
                .lock()
                .attempt_owner
                .as_ref()
                .unwrap()
                .cancel_initial();
        }));
    }
    let reply = prepared_start(engine, picked_params()).await;
    assert_eq!(
        reply["error"]["data"]["code"], "cerastream.state.start_cancelled",
        "{reply}"
    );
    assert_eq!(opened_ports(), [Some("5-1")]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_bad_open_still_streams_the_pick() {
    if !in_own_process(module_path!(), "first_bad_open_still_streams_the_pick") {
        return;
    }
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let engine = Arc::new(engine_with(&fixture, vec![a]));
    let (sent, payload) = tokio::sync::oneshot::channel();
    {
        let mut bus = BUS.lock();
        let bus = bus.as_mut().unwrap();
        bus.first_payload = Some(sent);
        bus.fault = Some(Fault::First);
        bus.on_open = Some(Box::new(plug_twin_first));
    }
    let reply = prepared_start(Arc::clone(&engine), picked_params()).await;
    assert_eq!(
        reply["result"]["state"],
        "streaming",
        "{reply} {:?}",
        opened_ports()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(3), payload)
            .await
            .unwrap()
            .unwrap()
            > 0
    );
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let switch = session.switch.as_ref().unwrap();
        assert_eq!(
            switch.property::<gst::Pad>("active-pad"),
            *session.leg_pad(A).unwrap()
        );
    }
    engine.stop(None).await.unwrap();
    assert_eq!(opened_ports(), [Some("5-1"); 3]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_pick_never_sends_the_playable_twin() {
    if !in_own_process(module_path!(), "failed_pick_never_sends_the_playable_twin") {
        return;
    }
    for (fault, cause, checks) in [
        (Fault::Persistent, CaptureCause::NegotiationFailed, 2),
        (Fault::Busy, CaptureCause::DeviceBusy, 1),
        (Fault::First, CaptureCause::SourceChanged, 1),
    ] {
        let fixture = Fixture::new();
        let a = bench(fixture.root());
        let twin = discovered(C, "6-1", &plug("6-1", "6", "9", SERIAL, true));
        let engine = Arc::new(engine_with(&fixture, vec![a, twin]));
        let (sent, mut payload) = tokio::sync::oneshot::channel();
        {
            let mut bus = BUS.lock();
            let bus = bus.as_mut().unwrap();
            bus.first_payload = Some(sent);
            bus.fault = Some(fault);
            if fault == Fault::First {
                bus.on_open = Some(Box::new(renumber_a));
            }
        }
        let reply = prepared_start(Arc::clone(&engine), picked_params()).await;
        engine
            .teardown_bounded(Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(
            reply["error"]["data"]["capture_causes"],
            serde_json::json!([{"device": A, "cause": cause}]),
            "{reply}"
        );
        let mut expected = vec![Some("5-1"); checks];
        expected.push(Some("6-1"));
        assert_eq!(opened_ports(), expected, "{reply}");
        assert!(matches!(
            payload.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
    }
}
