use super::*;
use crate::engine::capture_rebind::START_PROBE_TIMEOUT;
use cerastream_transport::ReconnectCancel;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(4);
type Verdict = Result<LegReadiness, EngineError>;

fn held_probe(
    owner: &CaptureRelease,
    frames: i32,
    while_closing: impl FnOnce(&mpsc::Receiver<Verdict>, &ReconnectCancel) -> Option<Verdict>,
) -> Verdict {
    gst::init().unwrap();
    let mut spec = GraphSpec::new();
    spec.push(graph::ElementSpec::new("videotestsrc").prop("num-buffers", frames.to_string()));
    let probe = build_capture_probe(&spec).unwrap();
    let (entered, closing) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let gate = parking_lot::Mutex::new(Some(held));
    let bus = probe.0.bus().unwrap();
    bus.set_sync_handler(move |_, message| {
        if matches!(message.view(), gst::MessageView::StateChanged(s)
            if s.old() == gst::State::Paused && s.current() == gst::State::Ready)
        {
            let waiting = gate.lock().take();
            if let Some(held) = waiting {
                let _ = entered.send(());
                let _ = held.recv_timeout(BOUND);
            }
        }
        gst::BusSyncReply::Pass
    });
    let (settling, wait) = mpsc::channel();
    owner.on_settle(settling.clone());
    let stop = ReconnectCancel::default();
    let cancelled = || stop.check().is_err();
    let (result, done) = mpsc::channel();
    let verdict = std::thread::scope(|scope| {
        scope.spawn(move || {
            let observed = run_capture_probe(
                probe,
                Instant::now() + START_PROBE_TIMEOUT,
                Some(owner),
                ProbeWait::Start(&cancelled, ("camera", 1)),
            );
            result.send(observed).unwrap();
            let _ = settling.send(());
        });
        closing.recv_timeout(BOUND).unwrap();
        // Either the short guard expired into settlement, or the old code
        // already returned its refusal. The native close is still parked.
        wait.recv_timeout(BOUND).unwrap();
        assert!(!owner.can_open());
        let early = while_closing(&done, &stop);
        assert!(!owner.can_open());
        release.send(()).unwrap();
        early.unwrap_or_else(|| done.recv_timeout(BOUND).unwrap())
    });
    owner.workers_finished();
    bus.unset_sync_handler();
    assert!(owner.can_open());
    verdict
}

#[test]
fn late_close_on_an_ordinary_start_keeps_the_frame() {
    let owner = CaptureRelease::default();
    let result = held_probe(&owner, 1, |done, _| {
        // The reported close ran 6.6 ms past the short guard. Elapsed
        // time alone must never grant this still-parked camera.
        assert!(matches!(
            done.recv_timeout(Duration::from_millis(7)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        None
    });
    assert_eq!(result.unwrap(), LegReadiness::Playable);
}

#[test]
fn late_close_on_a_guarded_build_keeps_the_frame() {
    let owner = CaptureRelease::building(Instant::now() + BOUND, None);
    assert_eq!(
        held_probe(&owner, 1, |_, _| None).unwrap(),
        LegReadiness::Playable
    );
}

#[test]
fn late_close_without_a_frame_is_still_no_signal() {
    let owner = CaptureRelease::building(Instant::now() + BOUND, None);
    assert_eq!(
        held_probe(&owner, 0, |_, _| None).unwrap(),
        LegReadiness::Unavailable(CaptureCause::NoSignal)
    );
}

#[test]
fn build_expiry_does_not_release_a_parked_camera() {
    gst::init().unwrap();
    let owner = CaptureRelease::building(Instant::now() + Duration::from_millis(750), None);
    let result = held_probe(&owner, 1, |done, _| {
        Some(done.recv_timeout(Duration::from_secs(1)).unwrap())
    });
    assert_eq!(
        result.unwrap_err().to_string(),
        "internal engine error: guarded build deadline exhausted"
    );
}

#[test]
fn stop_while_settling_leaves_the_close_owned() {
    let cancel = Arc::new(ReconnectCancel::default());
    let owner = CaptureRelease::building(Instant::now() + BOUND, Some(cancel.clone()));
    let result = held_probe(&owner, 1, |done, _| {
        cancel.cancel();
        Some(done.recv_timeout(Duration::from_secs(1)).unwrap())
    });
    assert!(matches!(result, Err(EngineError::StartCancelled)));

    let result = held_probe(&CaptureRelease::default(), 1, |done, stop| {
        stop.cancel();
        Some(done.recv_timeout(Duration::from_secs(1)).unwrap())
    });
    assert!(matches!(result, Err(EngineError::StartCancelled)));
}

#[test]
fn a_child_still_in_ready_prevents_a_second_open() {
    gst::init().unwrap();
    let mut spec = GraphSpec::new();
    spec.push(graph::ElementSpec::new("videotestsrc").prop("num-buffers", "1"));
    let probe = build_capture_probe(&spec).unwrap();
    let child = gst::ElementFactory::make("identity").build().unwrap();
    probe.0.add(&child).unwrap();
    child.set_locked_state(true);
    child.set_state(gst::State::Ready).unwrap();
    let owner = CaptureRelease::building(Instant::now() + BOUND, None);
    let result = run_capture_probe(
        probe,
        Instant::now() + START_PROBE_TIMEOUT,
        Some(&owner),
        ProbeWait::Start(&|| false, ("camera", 1)),
    );
    let held = !owner.can_open();
    child.set_state(gst::State::Null).unwrap();
    assert!(owner.release_all());
    assert!(held);
    assert_eq!(
        result.unwrap_err().to_string(),
        "internal engine error: guarded video probe release unconfirmed"
    );
}

#[test]
fn missing_observation_after_a_worker_panic_is_not_readiness() {
    gst::init().unwrap();
    let owner = CaptureRelease::building(Instant::now() + BOUND, None);
    let result = observe_then_close(&gst::Pipeline::new(), Some(&owner), |_| {
        panic!("no observation receipt")
    });
    assert!(result.is_err());
    assert!(!owner.can_open());
}
