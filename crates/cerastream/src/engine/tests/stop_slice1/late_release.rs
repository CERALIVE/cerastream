//! Work that outlasts its limit outside the graph's own release: another
//! operation's lifecycle hold, the audio backend restore, and a failed legacy
//! Start's unwind. Each fences Start until everything is verifiably released.

use super::eos::{
    assert_next_stream, assert_release_refused, install_playing, install_stream, GatedPipeline,
};
use super::*;
use crate::engine::audio_backend::{AudioMonitorFactory, AudioMonitorHandle};
use cerastream_core::config::AudioBackend;
use cerastream_core::sources::DeviceRegistry;

const LIMIT: Duration = Duration::from_secs(1);

// ---- Another operation holds lifecycle past the Stop's limit ----

/// Stop stream `id` while this test holds lifecycle, and return once the Stop's
/// limit has quarantined it in place.
async fn stop_behind_a_holder(engine: &Engine, server: &Server, id: &Value, cause: &str) -> Peer {
    *engine.runner.seams.retirement_limit.lock() = Some(LIMIT);
    let (mut observer, _) = observe(server).await;
    let lifecycle = engine.lifecycle.lock().await;
    let mut stopper = Peer::connect(server).await;
    let target = match cause {
        "client" => Value::Null,
        cause => json!({"attempt_id": id, "cause": cause}),
    };
    stopper.send("stop", target).await;
    let end = until(&mut observer, |f| f["last_end"]["stream_id"] == *id).await;
    assert_end(&end, id, "quarantined", cause);
    assert_view(&end, "stopping", Some(id), false);
    assert!(!engine.watchdog_healthy());
    drop(lifecycle);
    observer
}

/// Nothing had taken the graph when its end was published. It is retired as soon
/// as the other operation lets go, and Start waits for that release.
async fn a_stop_behind_another_operation(cause: &str) {
    let (engine, _, server) = setup();
    let pipeline: GatedPipeline = glib::Object::new();
    let (id, _) = install_playing(&engine, pipeline.upcast_ref(), false).await;
    let (closing, (at_null, allow_null)) = seam();
    *pipeline.imp().closing.lock() = Some(closing);
    let mut observer = stop_behind_a_holder(&engine, &server, &id, cause).await;

    reached(at_null).await;
    let mut operator = Peer::connect(&server).await;
    assert_start_fenced(&mut operator).await;
    assert!(!engine.watchdog_healthy());
    allow_null.send(()).unwrap();
    let vacant = until(&mut observer, |f| f["vacant"] == true).await;
    assert_view(&vacant, "idle", None, true);
    assert_end(&vacant, &id, "quarantined", cause);
    assert_eq!(pipeline.current_state(), gst::State::Null);
    assert_next_stream(&engine, &server, &mut operator).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_quarantined_behind_another_operation_is_retired_when_it_lets_go() {
    a_stop_behind_another_operation("operator").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untargeted_stop_quarantined_behind_another_operation_is_retired_too() {
    a_stop_behind_another_operation("client").await;
}

/// Between two graphs there is no session to retire, only the handback to prove.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_graphless_stream_quarantined_behind_another_operation_releases() {
    let (engine, _, server) = setup();
    let id = install_stream(&engine, None);
    let (handing_back, release) = arm(&engine.runner.seams.handback);
    let mut observer = stop_behind_a_holder(&engine, &server, &id, "operator").await;

    reached(handing_back).await;
    let mut operator = Peer::connect(&server).await;
    assert_start_fenced(&mut operator).await;
    release.send(()).unwrap();
    let vacant = until(&mut observer, |f| f["vacant"] == true).await;
    assert_view(&vacant, "idle", None, true);
    assert_end(&vacant, &id, "quarantined", "operator");
    assert_next_stream(&engine, &server, &mut operator).await;
}

/// A settings change dropped while its old graph releases leaves a stream that
/// only its slot's limit ends. The runner asks for the handback nobody else will.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_dropped_during_its_release_still_hands_preview_back() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut operator).await;
    let (recorded, store) = arm(&engine.runner.seams.release_recorded);
    let (mut observer, _) = observe(&server).await;
    engine.retire_session();
    reached(recorded).await;
    engine.expire_matched_slot(&mut engine.inner.lock());
    let end = until(&mut observer, |f| f["last_end"]["stream_id"] == id).await;
    assert_end(&end, &id, "quarantined", "engine");
    assert_start_fenced(&mut operator).await;
    assert!(engine.preview_leg.session_active());

    store.send(()).unwrap();
    let vacant = until(&mut observer, |f| f["vacant"] == true).await;
    assert_view(&vacant, "idle", None, true);
    assert_end(&vacant, &id, "quarantined", "engine");
    assert!(!engine.preview_leg.session_active());
    assert_next_stream(&engine, &server, &mut operator).await;
}

/// The other operation letting go is not the proof; the graph's NULL is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_graph_left_behind_another_operation_that_refuses_null_stays_fenced() {
    let (engine, _, server) = setup();
    let pipeline = gst::Pipeline::new();
    let element = refusing(false);
    let (closing, (at_null, allow_null)) = seam();
    *element.imp().closing.lock() = Some(closing);
    pipeline.add(&element).unwrap();
    let (id, _) = install_playing(&engine, &pipeline, false).await;
    stop_behind_a_holder(&engine, &server, &id, "operator").await;

    reached(at_null).await;
    allow_null.send(()).unwrap();
    let mut operator = Peer::connect(&server).await;
    assert_release_refused(&engine, &server, &mut operator, &id).await;
    element.imp().refuse.store(false, Ordering::Release);
}

/// The limit's own thread can run after the holder let go and the Stop gave up,
/// so nothing else would wake the runner for the end it publishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quarantine_published_after_lifecycle_was_free_still_retires() {
    let (engine, _, server) = setup();
    let id = install_stream(&engine, Some(Session::fake(Arc::new(Counting::default()))));
    *engine.runner.seams.retirement_limit.lock() = Some(Duration::ZERO);
    let (mut observer, _) = observe(&server).await;
    let record = engine.inner.lock().current_record().cloned().unwrap();
    engine.arm_stop_deadline(&record);

    let vacant = until(&mut observer, |f| f["vacant"] == true).await;
    assert_view(&vacant, "idle", None, true);
    assert_end(&vacant, &id, "quarantined", "engine");
    let mut operator = Peer::connect(&server).await;
    assert_next_stream(&engine, &server, &mut operator).await;
}

// ---- The audio backend restore outlasts its limit ----

struct HeldMonitor {
    /// Parks the first switch to ALSA; `false` or a dropped sender refuses it.
    switching: parking_lot::Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<bool>)>>,
}

struct Listed;

impl AudioMonitorHandle for Listed {
    fn wait_initial_enumeration(&self, _: Duration) -> bool {
        true
    }
    fn stop(&mut self) {}
}

impl AudioMonitorFactory for HeldMonitor {
    fn start(
        &self,
        _: Arc<std::sync::Mutex<DeviceRegistry>>,
        backend: AudioBackend,
    ) -> Result<Box<dyn AudioMonitorHandle>, String> {
        if backend == AudioBackend::Alsa {
            let held = self.switching.lock().take();
            if let Some((entered, resume)) = held {
                entered.send(()).unwrap();
                if !resume.recv().unwrap_or(false) {
                    return Err("the monitor refused ALSA".into());
                }
            }
        }
        Ok(Box::new(Listed))
    }
}

/// Hold the engine's next switch to ALSA inside the native call.
fn hold_alsa(engine: &Engine) -> (mpsc::Receiver<()>, mpsc::Sender<bool>) {
    let (entered, switching) = mpsc::channel();
    let (resume, held) = mpsc::channel();
    engine
        .install_test_audio_monitor(Arc::new(HeldMonitor {
            switching: parking_lot::Mutex::new(Some((entered, held))),
        }))
        .unwrap();
    assert_eq!(engine.monitor_backend(), Some(AudioBackend::Pipewire));
    (switching, resume)
}

/// Stop a stream whose restore to a saved ALSA is held, and return once the
/// limit has passed for the slot and for the restore itself. The short limit is
/// set after the Stop armed its own, longer one, so only the slot's can publish
/// this quarantine.
async fn stop_past_a_held_restore(
    engine: &Engine,
    server: &Server,
) -> (Value, Peer, Peer, mpsc::Sender<bool>) {
    let mut operator = Peer::connect(server).await;
    let id = start_legacy(server, &mut operator).await;
    let (switching, resume) = hold_alsa(engine);
    engine.cfg.lock().audio.backend = AudioBackend::Alsa;
    let (mut observer, _) = observe(server).await;
    let (parked, go) = arm(&engine.runner.seams.pass_start);
    let mut stopper = stop_accepted(server, &mut observer, &id).await;
    reached(parked).await;
    *engine.runner.seams.retirement_limit.lock() = Some(LIMIT);
    go.send(()).unwrap();
    reached(switching).await;
    let overdue = record(&engine.runner.seams.completion_settled);
    let end = until(&mut observer, |f| f["last_end"]["stream_id"] == id).await;
    assert_end(&end, &id, "quarantined", "operator");
    assert_view(&end, "stopping", Some(&id), false);
    assert_eq!(stopper.next().await["result"]["outcome"], "quarantined");
    reached(overdue).await;
    assert_start_fenced(&mut operator).await;
    assert!(!engine.watchdog_healthy());
    (id, observer, operator, resume)
}

async fn slot_past_its_limit(engine: &Engine) {
    timeout(BOUND, async {
        loop {
            let changed = engine.runner.changed.notified();
            let slot = engine.inner.lock().retiring.as_ref().map(|s| s.failed());
            if slot.expect("the change holds its slot") {
                return;
            }
            changed.await;
        }
    })
    .await
    .expect("the slot's limit passed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_audio_backend_restore_admits_start() {
    let (engine, _, server) = setup();
    let (id, mut observer, mut operator, resume) = stop_past_a_held_restore(&engine, &server).await;

    resume.send(true).unwrap();
    let vacant = until(&mut observer, |f| f["vacant"] == true).await;
    assert_view(&vacant, "idle", None, true);
    assert_end(&vacant, &id, "quarantined", "operator");
    assert_eq!(engine.monitor_backend(), Some(AudioBackend::Alsa));
    assert_next_stream(&engine, &server, &mut operator).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_audio_backend_restore_that_fails_keeps_start_fenced() {
    let (engine, _, server) = setup();
    let (id, _observer, mut operator, resume) = stop_past_a_held_restore(&engine, &server).await;

    resume.send(false).unwrap();
    assert_release_refused(&engine, &server, &mut operator, &id).await;
}

/// No stream is involved: an idle change of the audio backend fences Start while
/// it runs. Past the limit it is still pending, so its late apply is the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_idle_audio_backend_change_applies_and_admits_start() {
    let (engine, _, server) = setup();
    budget(&engine, 30_000);
    let (switching, resume) = hold_alsa(&engine);
    *engine.runner.seams.retirement_limit.lock() = Some(LIMIT);
    let (mut observer, _) = observe(&server).await;
    let mut reload = Peer::connect(&server).await;
    reload
        .send("reload-config", json!({"audio":{"backend":"alsa"}}))
        .await;
    reached(switching).await;
    let overdue = record(&engine.runner.seams.completion_settled);
    reached(overdue).await;
    slot_past_its_limit(&engine).await;
    let mut operator = Peer::connect(&server).await;
    assert_start_fenced(&mut operator).await;
    assert_view(&view(&server).await, "idle", None, false);

    resume.send(true).unwrap();
    let vacant = until(&mut observer, |f| f["vacant"] == true).await;
    assert_view(&vacant, "idle", None, true);
    assert_eq!(reload.next().await["result"]["applies"], "next-session");
    assert_eq!(engine.monitor_backend(), Some(AudioBackend::Alsa));
    assert_eq!(engine.cfg.lock().audio.backend, AudioBackend::Alsa);
    assert_next_stream(&engine, &server, &mut operator).await;
}

// ---- A failed legacy Start's unwind outlasts its limit ----

/// A legacy Start fails to play and its graph is still closing at the limit.
/// Returns once that has quarantined it, with the close's release.
async fn fail_start_past_its_limit(
    engine: &Engine,
    server: &Server,
    refuse: bool,
    stop: bool,
) -> (Value, Peer, Peer, RefusesNull, mpsc::Sender<()>) {
    budget(engine, 30_000);
    let element = refusing(true);
    element.imp().refuse.store(refuse, Ordering::Release);
    let (closing, (unwinding, release)) = seam();
    *element.imp().closing.lock() = Some(closing);
    custody::first_build_carries(engine, &element);
    *engine.runner.seams.retirement_limit.lock() = Some(LIMIT);
    let (mut observer, _) = observe(server).await;
    let mut operator = Peer::connect(server).await;
    let id = legacy_start_until(server, &mut operator, unwinding).await;
    let cause = if stop {
        stop_accepted(server, &mut observer, &id).await;
        "operator"
    } else {
        "engine"
    };
    let end = until(&mut observer, |f| f["last_end"]["stream_id"] == id).await;
    assert_end(&end, &id, "quarantined", cause);
    assert_view(&end, "stopping", Some(&id), false);
    let failed = operator.next().await;
    assert!(failed.get("error").is_some(), "{failed}");
    assert_start_fenced(&mut operator).await;
    (id, observer, operator, element, release)
}

async fn a_failed_start_unwound_late(stop: bool) {
    let (engine, _, server) = setup();
    let (id, mut observer, mut operator, element, release) =
        fail_start_past_its_limit(&engine, &server, false, stop).await;

    release.send(()).unwrap();
    let vacant = until(&mut observer, |f| f["vacant"] == true).await;
    assert_view(&vacant, "idle", None, true);
    assert_end(
        &vacant,
        &id,
        "quarantined",
        if stop { "operator" } else { "engine" },
    );
    assert_eq!(element.current_state(), gst::State::Null);
    assert!(
        !engine.preview_leg.session_active(),
        "preview was never handed back"
    );
    assert_next_stream(&engine, &server, &mut operator).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_start_unwound_past_its_limit_admits_start() {
    a_failed_start_unwound_late(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_failed_start_unwound_past_its_limit_admits_start() {
    a_failed_start_unwound_late(true).await;
}

/// A Start that failed without a graph is quarantined before the section that
/// ends it. Its preview comes back through the handback, not ahead of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_start_with_no_graph_quarantined_in_place_hands_back_once() {
    let (engine, _, server) = setup();
    let builds = AtomicUsize::new(0);
    engine.set_test_session_factory(Arc::new(move || {
        if builds.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(EngineError::Internal("injected build failure".into()));
        }
        Ok(Session::fake(Arc::new(Counting::default())))
    }));
    let (between, go) = arm(&engine.runner.seams.failed_start_between);
    let (handing_back, release) = arm(&engine.runner.seams.handback);
    let (mut observer, _) = observe(&server).await;
    let mut operator = Peer::connect(&server).await;
    let id = legacy_start_until(&server, &mut operator, between).await;
    *engine.runner.seams.retirement_limit.lock() = Some(LIMIT);
    stop_accepted(&server, &mut observer, &id).await;
    let end = until(&mut observer, |f| f["last_end"]["stream_id"] == id).await;
    assert_end(&end, &id, "quarantined", "operator");

    go.send(()).unwrap();
    reached(handing_back).await;
    let failed = operator.next().await;
    assert!(failed.get("error").is_some(), "{failed}");
    assert_start_fenced(&mut operator).await;
    assert!(
        engine.preview_leg.session_active(),
        "preview came back ahead of the handback"
    );
    release.send(()).unwrap();
    let vacant = until(&mut observer, |f| f["vacant"] == true).await;
    assert_view(&vacant, "idle", None, true);
    assert_end(&vacant, &id, "quarantined", "operator");
    assert!(!engine.preview_leg.session_active());
    assert_next_stream(&engine, &server, &mut operator).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_start_that_refuses_null_past_its_limit_stays_fenced() {
    let (engine, _, server) = setup();
    let (id, _observer, mut operator, element, release) =
        fail_start_past_its_limit(&engine, &server, true, false).await;
    let (closing_again, (retried, _never)) = seam();
    *element.imp().closing.lock() = Some(closing_again);

    release.send(()).unwrap();
    assert_release_refused(&engine, &server, &mut operator, &id).await;
    assert!(retried.try_recv().is_err(), "the refused NULL was retried");
    element.imp().closing.lock().take();
    element.imp().refuse.store(false, Ordering::Release);
}
