use super::*;
use cerastream_ipc::messages::{ChangeConfigResult, ConfigChangePhase};

#[path = "delivered_standby.rs"]
mod delivered_standby;

#[derive(Debug, PartialEq)]
struct Air {
    active: String,
    down: Vec<String>,
    since: Option<u64>,
    ceiling: u32,
    rate: Option<f64>,
}

fn air(engine: &Engine) -> Option<Air> {
    let inner = engine.inner.lock();
    let session = inner.session.as_ref()?;
    Some(Air {
        active: session.active.clone(),
        down: session.cameras.lost(),
        since: session.capture_status().unwrap().standby_since_ms,
        ceiling: session.bounds.get().max_kbps,
        rate: inner.current_params.as_ref()?.framerate,
    })
}

struct Trial {
    engine: Arc<Engine>,
    record: Arc<Recorder>,
    film: Arc<Film>,
    frames: Arc<AtomicUsize>,
    tick: Arc<Notify>,
    release: Option<std::sync::mpsc::Sender<()>>,
    change: tokio::task::JoinHandle<ChangeConfigResult>,
    rollback: bool,
}

impl Trial {
    async fn black_before_send(&self) -> Air {
        timeout(Duration::from_secs(2), async {
            while !self.film.program.lock().ends_with(&[16, 16]) {
                self.tick.notified().await;
            }
        })
        .await
        .unwrap();
        assert!(self.film.bytes.lock().is_empty());
        assert!(!self.change.is_finished());
        let black = air(&self.engine).unwrap();
        assert_eq!(black.active, "standby");
        assert!(black.since.is_some() && black.ceiling == 500);
        assert_eq!(black.down, ["front"]);
        black
    }

    async fn start(f: &Fixture, rollback: bool, delay: usize, hold_send: bool) -> Self {
        let (engine, record) = setup_cameras(f, &["front", "rear"], false);
        *record.scene.lock() = Scene::Open;
        let mut first = params("none");
        first.input_id = Some("front".into());
        engine.start(first).await.unwrap();
        record.confirm(&engine).await;

        let frames = Arc::new(AtomicUsize::new(0));
        let count = frames.clone();
        let tick = Arc::new(Notify::new());
        let progress = tick.clone();
        if hold_send {
            *record.scene.lock() = Scene::NoRear;
        }
        let build = engine.test_leg_realizer.lock().clone().unwrap();
        engine.set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
            let leg = build(pipeline, switch, id, index)?;
            if id == "rear" {
                let seen = count.clone();
                let signal = progress.clone();
                leg.as_ref().unwrap().elements[0]
                    .static_pad("src")
                    .unwrap()
                    .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                        signal.notify_one();
                        if seen.fetch_add(1, Ordering::SeqCst) < delay {
                            gst::PadProbeReturn::Drop
                        } else {
                            gst::PadProbeReturn::Ok
                        }
                    })
                    .unwrap();
            }
            Ok(leg)
        }));
        record.reject.store(rollback, Ordering::SeqCst);
        let (at, resume) = outcomes::pause(&engine);
        let e = engine.clone();
        let change = tokio::spawn(async move { outcomes::edit(&e).await });
        timeout(Duration::from_secs(5), at).await.unwrap().unwrap();
        assert_eq!(record.films.lock().len(), 2 + usize::from(rollback));
        let film = record.last();
        timeout(Duration::from_secs(2), async {
            while frames.load(Ordering::SeqCst) < 6 {
                tick.notified().await;
            }
        })
        .await
        .unwrap();
        let front = film
            .pipeline
            .upgrade()
            .unwrap()
            .by_name("capleg:front:0")
            .unwrap();
        let release = if hold_send {
            let (release, parked) = std::sync::mpsc::channel();
            *record.hold.lock() = Some(parked);
            resume.send(()).unwrap();
            timeout(Duration::from_secs(2), record.waiting.notified())
                .await
                .unwrap();
            assert_eq!(air(&engine).unwrap().active, "front");
            front
                .static_pad("src")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop)
                .unwrap();
            gst::element_error!(front, gst::StreamError::Failed, ("selected camera lost"));
            Some(release)
        } else {
            if delay > 0 {
                assert!(frames.load(Ordering::SeqCst) < delay);
            }
            gst::element_error!(front, gst::StreamError::Failed, ("selected camera lost"));
            resume.send(()).unwrap();
            None
        };
        Self {
            engine,
            record,
            film,
            frames,
            tick,
            release,
            change,
            rollback,
        }
    }

    async fn check(self, delayed: bool) {
        let reply = timeout(Duration::from_secs(8), self.change)
            .await
            .unwrap()
            .unwrap();
        let count = self.frames.load(Ordering::SeqCst);
        let live = air(&self.engine);
        let good = self.engine.known_good_confirmed().unwrap();
        let sent = self.film.bytes.lock().len();
        let graph_count = self.record.films.lock().len();
        let current = Arc::ptr_eq(&self.record.last(), &self.film);
        let raw_at_reply = self.film.program.lock().clone();
        if current {
            self.record
                .until(|| self.film.bytes.lock().len() > sent)
                .await;
        }
        self.engine.stop(None).await.unwrap();
        let (phase, rate) = if self.rollback {
            (ConfigChangePhase::Reverted, 30.0)
        } else {
            (ConfigChangePhase::Applied, 25.0)
        };
        assert_eq!(
            reply.phase, phase,
            "frames={count} graphs={graph_count} {live:?} {reply:?}"
        );
        assert!(current && graph_count == 2 + usize::from(self.rollback));
        assert!(sent > 0);
        assert_eq!(
            live,
            Some(Air {
                active: "rear".into(),
                down: vec!["front".into()],
                since: None,
                ceiling: 3000,
                rate: Some(rate),
            })
        );
        assert_eq!(good.input_id.as_deref(), Some("rear"));
        assert_eq!(good.framerate, Some(rate));
        assert!(raw_at_reply.ends_with(&[235, 235]), "{raw_at_reply:?}");
        if delayed {
            assert!(count > 30 && raw_at_reply.contains(&16), "{raw_at_reply:?}");
        }
        assert_path(&self.film.program.lock(), 81, 16, 235);
        let decoded = decoded_luma(&self.film.bytes.lock(), "mpegts");
        assert_path(&decoded, 70, 0, 255);
    }
}

// The only valid sequence is chosen camera, optional black, then spare.
fn assert_path(frames: &[u8], first: u8, black: u8, spare: u8) {
    let cut = frames.partition_point(|&p| p == first);
    let next = cut + frames[cut..].partition_point(|&p| p == black);
    assert!(
        cut > 0
            && next < frames.len()
            && frames[..cut].iter().all(|&p| p == first)
            && frames[cut..next].iter().all(|&p| p == black)
            && frames[next..].iter().all(|&p| p == spare),
        "{frames:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_ready_spare() {
    Trial::start(&Fixture::new(), false, 0, false)
        .await
        .check(false)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_warming_spare() {
    Trial::start(&Fixture::new(), false, 30, false)
        .await
        .check(true)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_ready_spare() {
    Trial::start(&Fixture::new(), true, 0, false)
        .await
        .check(false)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_warming_spare() {
    Trial::start(&Fixture::new(), true, 30, false)
        .await
        .check(true)
        .await;
}

async fn held_send(rollback: bool) {
    let f = Fixture::new();
    let t = Trial::start(&f, rollback, 0, true).await;
    let (engine, film) = (&t.engine, &t.film);
    let mut black = None;
    let observed = timeout(Duration::from_secs(2), async {
        loop {
            if !Arc::ptr_eq(&t.record.last(), film) || t.change.is_finished() {
                return;
            }
            if black.is_none() && film.program.lock().last() == Some(&16) {
                black = air(engine);
                *t.record.scene.lock() = Scene::Open;
            }
            if film.program.lock().ends_with(&[235; 5]) {
                return;
            }
            t.tick.notified().await;
        }
    })
    .await;
    let spare = air(engine);
    let raw = film.program.lock().clone();
    let pending = !t.change.is_finished();
    let bytes = film.bytes.lock().len();
    *t.record.scene.lock() = Scene::Open;
    t.release.unwrap().send(()).unwrap();
    let reply = timeout(Duration::from_secs(8), t.change)
        .await
        .unwrap()
        .unwrap();
    if Arc::ptr_eq(&t.record.last(), film) {
        t.record.until(|| film.bytes.lock().len() >= 5640).await;
    }
    engine.stop(None).await.unwrap();
    assert!(
        observed.is_ok() && pending && bytes == 0,
        "{black:?} {spare:?} {raw:?} {reply:?}"
    );
    let black = black.unwrap();
    assert_eq!(black.active, "standby");
    assert_eq!(black.down, ["front"]);
    assert!(
        black.since.is_some() && black.ceiling == 500,
        "{black:?} {spare:?} {raw:?}"
    );
    assert!(raw.contains(&16) && raw.ends_with(&[235; 5]), "{raw:?}");
    assert_eq!(
        spare,
        Some(Air {
            active: "rear".into(),
            down: vec!["front".into()],
            since: None,
            ceiling: 3000,
            rate: Some(if rollback { 30. } else { 25. }),
        })
    );
    assert_eq!(
        reply.phase,
        if rollback {
            ConfigChangePhase::Reverted
        } else {
            ConfigChangePhase::Applied
        }
    );
    assert!(decoded_luma(&film.bytes.lock(), "mpegts")
        .iter()
        .any(|&y| y > 200));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_requires_send_and_accounts_for_temporary_standby() {
    held_send(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_requires_send_and_accounts_for_temporary_standby() {
    held_send(true).await;
}

// Even a completely healthy transport carrying black proves neither the
// warming camera nor the new settings. Its old open must remain recoverable.
async fn outlast_window(rollback: bool) {
    let f = Fixture::new();
    let t = Trial::start(&f, rollback, 0, true).await;
    let first = t.black_before_send().await;
    t.release.unwrap().send(()).unwrap();
    let reply = timeout(Duration::from_secs(8), t.change)
        .await
        .unwrap()
        .unwrap();
    let last = air(&t.engine);
    let retained = Arc::ptr_eq(&t.record.last(), &t.film);
    let bytes = t.film.bytes.lock().len();
    *t.record.scene.lock() = Scene::Open;
    if retained {
        // Drive real supervision from observed frames, not a retry timer.
        *t.engine.device_registry_guard() = registry_with_devices(vec![camera("rear")]);
        t.record
            .until(|| {
                t.engine.capture_rebind_tick();
                t.film.program.lock().last() == Some(&235)
            })
            .await;
    }
    let back = air(&t.engine);
    let known = t.engine.known_good_confirmed().unwrap();
    t.engine.stop(None).await.unwrap();
    assert_eq!(
        reply.phase,
        ConfigChangePhase::RollbackFailed,
        "{first:?} {last:?} {reply:?}"
    );
    assert_eq!(reply.reason.as_deref(), Some("picture_unconfirmed_live"));
    assert_eq!(reply.state, StreamState::Streaming);
    assert!(retained && bytes > 0);
    assert_eq!(Some(first), last, "black age must not restart");
    let back = back.unwrap();
    assert_eq!(back.active, "rear");
    assert_eq!(back.since, None);
    assert_eq!(back.ceiling, 3000);
    assert_eq!(known.input_id.as_deref(), Some("front"));
    assert_eq!(known.framerate, Some(30.0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_cannot_prove_a_still_warming_spare_with_black() {
    outlast_window(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_cannot_prove_a_still_warming_spare_with_black() {
    outlast_window(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loss_of_the_last_warming_open_really_does_revert_apply() {
    let f = Fixture::new();
    let t = Trial::start(&f, false, 0, true).await;
    t.black_before_send().await;
    let rear = t
        .film
        .pipeline
        .upgrade()
        .unwrap()
        .by_name("capleg:rear:0")
        .unwrap();
    assert!(rear
        .static_pad("src")
        .unwrap()
        .push_event(gst::event::Eos::new()));
    t.release.unwrap().send(()).unwrap();
    let reply = timeout(Duration::from_secs(8), t.change)
        .await
        .unwrap()
        .unwrap();
    let restored = air(&t.engine).unwrap();
    t.engine.stop(None).await.unwrap();
    assert_eq!(reply.phase, ConfigChangePhase::Reverted, "{reply:?}");
    assert_eq!(reply.reason.as_deref(), Some("no_camera"));
    assert_eq!(t.record.films.lock().len(), 3);
    assert_eq!(restored.active, "front");
    assert_eq!(restored.rate, Some(30.0));
    assert_eq!(restored.since, None);
    assert_eq!(restored.ceiling, 3000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_black_does_not_start_a_rollback() {
    let f = Fixture::new();
    let t = Trial::start(&f, false, 0, true).await;
    t.engine.clone().serving();
    t.black_before_send().await;
    let id = t.engine.inner.lock().current_stream().unwrap().0;
    let stop = t.engine.stop(Some(
        serde_json::from_value(json!({
            "attempt_id":id,"cause":"operator"
        }))
        .unwrap(),
    ));
    tokio::pin!(stop);
    // Stop reserves the target synchronously and waits for native custody.
    // Release the send only after the cut-in has been recorded.
    poll_fn(|cx| {
        assert!(stop.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert!(t.engine.inner.lock().operator_stop_matched());
    t.release.unwrap().send(()).unwrap();
    let reply = timeout(Duration::from_secs(6), t.change)
        .await
        .unwrap()
        .unwrap();
    let stopped = timeout(Duration::from_secs(6), stop)
        .await
        .unwrap()
        .unwrap();
    t.engine.close_runner().await;
    assert_eq!(
        stopped.outcome,
        Some(cerastream_ipc::messages::TargetedStopOutcome::Released)
    );
    assert_eq!(reply.phase, ConfigChangePhase::RollbackFailed);
    assert_eq!(reply.reason.as_deref(), Some("stopped"));
    assert_eq!(t.record.films.lock().len(), 2);
    assert!(air(&t.engine).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn change_during_play_waits_for_the_open_spare() {
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["front", "rear"], false);
    *record.scene.lock() = Scene::Open;
    let mut first = params("none");
    first.input_id = Some("front".into());
    engine.start(first.clone()).await.unwrap();
    record.confirm(&engine).await;
    *record.scene.lock() = Scene::NoRear;
    first.framerate = Some(25.0);
    let owner = Arc::downgrade(&engine);
    engine.set_test_session_factory(Arc::new(move || {
        let mut session = owner.upgrade().unwrap().build_session(&first)?;
        offscreen::watch_change(&mut session, "front", true);
        Ok(session)
    }));
    let (at, resume) = outcomes::pause(&engine);
    let worker = engine.clone();
    let change = tokio::spawn(async move { outcomes::edit(&worker).await });
    timeout(Duration::from_secs(5), at).await.unwrap().unwrap();
    let film = record.last();
    let at_install = film.program.lock().last().copied();
    resume.send(()).unwrap();
    record.until(|| film.bytes.lock().len() >= 2632).await;
    let black = air(&engine).unwrap();
    *record.scene.lock() = Scene::Open;
    let reply = timeout(Duration::from_secs(6), change)
        .await
        .unwrap()
        .unwrap();
    let back = air(&engine).unwrap();
    engine.stop(None).await.unwrap();
    assert_eq!(at_install, Some(16));
    assert_eq!(black.active, "standby");
    assert!(black.since.is_some() && black.ceiling == 500);
    assert_eq!(reply.phase, ConfigChangePhase::Applied);
    assert_eq!(back.active, "rear");
    assert_eq!(back.since, None);
    assert_eq!(back.ceiling, 3000);
    assert_eq!(record.films.lock().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_live_loss_preserves_the_same_standby_accounting() {
    use crate::engine::capture_rebind::bus_error::CaptureErrorRouter;
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["front"], false);
    *record.scene.lock() = Scene::Open;
    let mut first = params("none");
    first.input_id = Some("front".into());
    engine.start(first).await.unwrap();
    record.confirm(&engine).await;
    let film = record.last();
    let front = film
        .pipeline
        .upgrade()
        .unwrap()
        .by_name("capleg:front:0")
        .unwrap();
    let router = CaptureErrorRouter::live(engine.inner.clone());
    router.route(Some(front.upcast_ref()), "front lost");
    record
        .until(|| film.program.lock().last() == Some(&16))
        .await;
    let black = air(&engine).unwrap();
    engine.settled_rebind_tick();
    record
        .until(|| film.program.lock().last() == Some(&81))
        .await;
    let back = air(&engine).unwrap();
    engine.stop(None).await.unwrap();
    assert_eq!(black.active, "standby");
    assert_eq!(black.down, ["front"]);
    assert!(black.since.is_some() && black.ceiling == 500);
    assert_eq!(
        back,
        Air {
            active: "front".into(),
            down: vec![],
            since: None,
            ceiling: 3000,
            rate: Some(30.),
        }
    );
}
