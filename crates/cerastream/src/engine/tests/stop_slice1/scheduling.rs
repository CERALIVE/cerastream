//! Runner scheduling: passes, kicks, requeue, shutdown and the daemon tick.

use super::*;

/// An identity-less backend fence completes while a lifecycle holder runs; no
/// tick, reload waiter or Start drives it. The runner, kicked when lifecycle is
/// released, finalizes it, and the next Start is admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn slice1_the_runner_alone_finalizes_an_identity_less_fence() {
    let (engine, _, server) = setup();
    let (mut observer, _) = observe(&server).await;
    let (commit, committed) = oneshot::channel::<()>();
    let backend = engine.cfg.lock().audio.backend;
    let receipt = {
        let _lifecycle = engine.lifecycle.lock().await;
        engine.install_idle_audio_reload(backend, async move {
            let _ = committed.await;
        })
    };
    until(&mut observer, |frame| frame["vacant"] == false).await;

    let lifecycle = engine.lifecycle.lock().await;
    let stored = Arc::clone(&engine.runner.changed).notified_owned();
    commit.send(()).unwrap();
    timeout(BOUND, stored)
        .await
        .expect("the backend apply stored its result");
    assert!(
        engine.inner.lock().retiring.is_some(),
        "nothing finalizes while lifecycle is held"
    );
    drop(lifecycle);

    let vacant = until(&mut observer, |frame| frame["vacant"] == true).await;
    assert_view(&vacant, "idle", None, true);
    timeout(BOUND, receipt)
        .await
        .unwrap()
        .unwrap()
        .expect("the idle reload succeeded");
    let mut operator = Peer::connect(&server).await;
    start_scoped(&mut operator).await;
}

/// Passes with no accepted Stop leave a healthy stream sending. So does a pass
/// that has runner-owned work beside it (defensive: S3 decides work first, so
/// only such a pass reaches the accepted-identity filter).
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn slice1_passes_without_a_stop_keep_a_healthy_stream_sending() {
    let (engine, _, server) = setup();
    let transports = counted(&engine);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    // Two passes, each kicked by a lifecycle release; the second starts only
    // after the first finished its exit step.
    for _ in 0..2 {
        let (entered, resume) = hold_after_snapshot(&engine, None);
        drop(engine.lifecycle.lock().await);
        reached(entered).await;
        resume.send(()).unwrap();
    }
    let (entered, resume) = hold_after_snapshot(&engine, None);
    engine.runner.kick();
    reached(entered).await;
    resume_until_idle(&engine, resume).await;
    let idle = engine.runner.acked.notified();
    tokio::pin!(idle);
    idle.as_mut().enable();
    let commit = install_fence(&engine);
    commit.send(()).unwrap();
    timeout(BOUND, idle)
        .await
        .expect("the fence's pass ran and the runner went idle");
    assert!(
        engine.inner.lock().retiring.is_none(),
        "the pass reaped the fence"
    );

    assert_view(&view(&server).await, "streaming", Some(&id), false);
    let transport = transports.lock()[0].clone();
    sends_through(&engine, &transport).await;
}

/// A Stop that replied `retiring` at its deadline still gets its end published
/// when the release completes later, with no tick and no lifecycle release. The
/// pass that installed A's slot saw it unfinished and the runner went idle, so
/// only the completion can wake it.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn slice1_a_late_release_publishes_the_owed_end_without_a_tick() {
    let pending = PendingStop::hold(false).await;
    let engine = Arc::clone(&pending.engine);
    budget(&engine, 0);
    let (mut observer, _) = observe(&pending.server).await;
    let mut operator = pending.operator;
    let id = pending.id.clone();
    let (entered, resume) = hold_after_snapshot(&engine, Some(&id));
    let first = operator
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(first["result"]["outcome"], "retiring", "{first}");
    reached(entered).await;
    resume_until_idle(&engine, resume).await;
    assert!(
        engine
            .inner
            .lock()
            .retiring
            .as_ref()
            .is_some_and(|slot| !slot.tasks_finished()),
        "A's slot is installed and unfinished"
    );

    pending.release.send(()).unwrap();
    let vacant = timeout(BOUND, until(&mut observer, |frame| frame["vacant"] == true))
        .await
        .expect("the completion published the owed end");
    assert_end(&vacant, &id, "released", "operator");
    assert_eq!(vacant["stop_settlement"]["outcome"], "released", "{vacant}");
}

/// A pass holding A as its target holds lifecycle, so A cannot end and B cannot
/// be admitted before it acts. It retires A once; B then starts and keeps sending.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_pass_held_after_its_snapshot_never_retires_the_successor() {
    let (engine, _, server) = setup();
    let transports = counted(&engine);
    let (mut observer, _) = observe(&server).await;
    let mut operator = Peer::connect(&server).await;
    let mut stopper = Peer::connect(&server).await;
    let a = start_scoped(&mut operator).await;

    let (entered, resume) = hold_after_snapshot(&engine, Some(&a));
    stopper
        .send("stop", json!({"attempt_id": a, "cause": "operator"}))
        .await;
    reached(entered).await;
    assert!(
        engine.lifecycle.try_lock().is_err(),
        "the pass snapshot its target outside its lifecycle hold"
    );
    resume.send(()).unwrap();
    assert_eq!(stopper.next().await["result"]["outcome"], "released");
    let b = start_scoped(&mut operator).await;
    // A later pass starting proves the held one finished.
    let (entered, resume) = hold_after_snapshot(&engine, None);
    engine.runner.kick();
    reached(entered).await;
    resume.send(()).unwrap();

    assert_view(&view(&server).await, "streaming", Some(&b), false);
    let b_transport = transports.lock().last().cloned().unwrap();
    sends_through(&engine, &b_transport).await;
    let frames = statuses(&engine, &mut observer).await;
    assert_eq!(settlements(&frames, &a), 1, "{frames:?}");
}

/// A slot task completes while an ordinary Stop, holding lifecycle, sits
/// between its advance and its wait. The wait was registered first, so the Stop
/// finishes at once, not at its deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_completion_between_advance_and_wait_wakes_the_waiter() {
    let pending = PendingStop::hold(false).await;
    let engine = Arc::clone(&pending.engine);
    budget(&engine, 30_000);
    let mut operator = pending.operator;
    let (entered, at_wait) = oneshot::channel();
    let (resume, held) = oneshot::channel();
    *engine.runner.seams.before_wait.lock() = Some((entered, held));
    operator.send("stop", Value::Null).await;
    timeout(BOUND, at_wait).await.unwrap().unwrap();

    pending.release.send(()).unwrap();
    // Every slot task (native release, then handback) stores its result before
    // the waiter resumes, so no completion is left to wake it later.
    timeout(BOUND, async {
        loop {
            let stored = Arc::clone(&engine.runner.changed).notified_owned();
            let finished = engine
                .inner
                .lock()
                .retiring
                .as_ref()
                .is_some_and(|slot| slot.tasks_finished());
            if finished {
                return;
            }
            stored.await;
        }
    })
    .await
    .expect("the slot tasks stored their results");
    resume.send(()).unwrap();
    let reply = operator.next_with_timeout(Duration::from_secs(2)).await;
    assert_eq!(reply["result"], json!({"state":"idle"}), "{reply}");
}

/// Shutdown finds the accepted Stop's pass running with another owed. It waits
/// for that pass to stop at a step boundary, then retires the stream with the
/// Stop's cause.
async fn shutdown_during_a_stop_pass(legacy: bool) {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = if legacy {
        start_legacy(&server, &mut operator).await
    } else {
        start_scoped(&mut operator).await
    };
    budget(&engine, 0);
    let (entered, resume) = hold_after_snapshot(&engine, Some(&id));
    let mut stopper = Peer::connect(&server).await;
    let stopped = stopper
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(stopped["result"]["outcome"], "retiring", "{stopped}");
    reached(entered).await;
    // Owe another pass while this one is parked.
    engine.runner.kick();

    budget(&engine, 30_000);
    let awaiting = engine.runner.seams.awaiting_ack.notified();
    let mut shutdown = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move { engine.shutdown().await }
    });
    tokio::select! {
        biased;
        () = awaiting => {}
        _ = &mut shutdown => panic!("shutdown went on while the Stop pass still ran"),
    }
    resume.send(()).unwrap();
    timeout(BOUND, shutdown).await.unwrap().unwrap();

    let end = engine
        .inner
        .lock()
        .last_end
        .clone()
        .expect("the stream ended");
    assert_eq!(serde_json::to_value(&end.stream_id).unwrap(), id);
    assert_eq!(end.cause, StopCause::Operator);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_shutdown_waits_for_the_running_pass_and_starts_none() {
    shutdown_during_a_stop_pass(false).await;
}

/// The legacy stream whose Stop was accepted is retired by shutdown itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_shutdown_retires_an_accepted_legacy_stream_with_its_cause() {
    shutdown_during_a_stop_pass(true).await;
}

/// The daemon tick wins an accepted Stop's exit from a plain thread outside
/// Tokio. It leaves that exit to the runner instead of retiring the stream on
/// the spot, so it needs no runtime, and the stream ends once with its cause.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_tick_outside_tokio_hands_the_stop_exit_to_the_runner() {
    let (engine, _, server) = setup();
    budget(&engine, 30_000);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    let (entered, resume) = arm(&engine.runner.seams.pass_start);
    let mut stopper = Peer::connect(&server).await;
    stopper
        .send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    until(&mut observer, |frame| frame["stop_cause"] == "operator").await;
    // A pass is parked before it decides, holding nothing: the tick goes first.
    reached(entered).await;
    let tick = std::thread::spawn({
        let engine = Arc::clone(&engine);
        move || engine.session_retirement_tick()
    });
    let ticked = tokio::task::spawn_blocking(move || tick.join())
        .await
        .unwrap();
    assert!(ticked.is_ok(), "the tick panicked outside Tokio");
    resume.send(()).unwrap();

    let stopped = stopper.next_with_timeout(BOUND).await;
    assert_eq!(stopped["result"]["outcome"], "released", "{stopped}");
    let frames = statuses(&engine, &mut observer).await;
    assert_eq!(settlements(&frames, &id), 1, "{frames:?}");
    assert_end(&view(&server).await, &id, "released", "operator");
}

/// An identity-less fence completes after the pass that saw it unfinished has
/// gone idle. With no tick, Stop or lifecycle release, the completion alone wakes
/// the runner, which publishes vacancy, and the next Start is admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn slice1_a_fence_completing_after_the_runner_went_idle_is_finalized() {
    let (engine, _, server) = setup();
    let (mut observer, _) = observe(&server).await;
    let (commit, committed) = oneshot::channel::<()>();
    let backend = engine.cfg.lock().audio.backend;
    let (entered, resume) = hold_after_snapshot(&engine, None);
    let receipt = {
        let _lifecycle = engine.lifecycle.lock().await;
        engine.install_idle_audio_reload(backend, async move {
            let _ = committed.await;
        })
    };
    // The pass that release kicked saw the fence unfinished.
    reached(entered).await;
    resume_until_idle(&engine, resume).await;

    commit.send(()).unwrap();
    let vacant = timeout(BOUND, until(&mut observer, |frame| frame["vacant"] == true))
        .await
        .expect("the completion alone woke the runner");
    assert_view(&vacant, "idle", None, true);
    timeout(BOUND, receipt)
        .await
        .unwrap()
        .unwrap()
        .expect("the idle reload succeeded");
    let mut operator = Peer::connect(&server).await;
    start_scoped(&mut operator).await;
}

/// A pass with nothing to finalize decides so under `inner` and never takes
/// lifecycle: right after a release, a non-blocking acquisition succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_pass_with_no_work_leaves_lifecycle_free() {
    let (engine, _, _server) = setup();
    let (decided, go) = arm(&engine.runner.seams.after_step0);
    let took = record(&engine.runner.seams.holding_step0);
    drop(engine.lifecycle.lock().await);
    let at_decision = tokio::task::spawn_blocking(move || decided.recv_timeout(BOUND))
        .await
        .unwrap();
    assert!(
        engine.lifecycle.try_lock().is_ok(),
        "a pass with no work held lifecycle"
    );
    at_decision.expect("the pass finished its step-0 section");
    assert!(
        took.try_recv().is_err(),
        "a pass with no work took lifecycle"
    );
    go.send(()).unwrap();
}

/// The runner closes after a pass ended owing another and before that pass did
/// anything. It runs no step: the completed fence its step 0 would reap is still
/// installed when the close is acknowledged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_close_before_the_owed_pass_starts_runs_no_step() {
    let (engine, _, _server) = setup();
    let (commit, committed) = oneshot::channel::<()>();
    let backend = engine.cfg.lock().audio.backend;
    let (entered, resume) = hold_after_snapshot(&engine, None);
    let _receipt = {
        let _lifecycle = engine.lifecycle.lock().await;
        engine.install_idle_audio_reload(backend, async move {
            let _ = committed.await;
        })
    };
    reached(entered).await;
    let stored = Arc::clone(&engine.runner.changed).notified_owned();
    commit.send(()).unwrap();
    timeout(BOUND, stored)
        .await
        .expect("the fence stored its result");
    // Owe another pass, and hold it before it does anything.
    engine.runner.kick();
    let (hold, (started, go)) = seam();
    *engine.runner.seams.pass_start.lock() = Some(hold);
    resume.send(()).unwrap();
    reached(started).await;

    assert!(engine.runner.close(), "the owed pass is running");
    go.send(()).unwrap();
    assert!(
        engine
            .runner
            .acknowledged(tokio::time::Instant::now() + BOUND)
            .await
    );
    assert!(
        engine.inner.lock().retiring.is_some(),
        "the closed runner reaped the fence"
    );
}

/// A lifecycle holder (recovery) keeps an identity-less slot while a pass
/// decides it has work; then the holder reaps the slot and releases lifecycle.
/// The pass tried lifecycle in the section that decided, so it never holds
/// lifecycle on the stale decision afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_stale_step0_decision_never_takes_lifecycle() {
    let (engine, _, _server) = setup();
    let held = engine.lifecycle.lock().await;
    let commit = install_fence(&engine);
    let (decided, go) = arm(&engine.runner.seams.after_step0);
    let took = record(&engine.runner.seams.holding_step0);
    engine.runner.kick();
    reached(decided).await;
    let stored = Arc::clone(&engine.runner.changed).notified_owned();
    commit.send(()).unwrap();
    timeout(BOUND, stored)
        .await
        .expect("the fence stored its result");
    {
        let mut inner = engine.inner.lock();
        engine.reap_session_retirement(&mut inner);
        assert!(inner.retiring.is_none(), "the holder reaped its slot");
    }
    drop(held);
    let idle = engine.runner.acked.notified();
    tokio::pin!(idle);
    idle.as_mut().enable();
    go.send(()).unwrap();
    let went_idle = timeout(BOUND, idle).await.is_ok();
    assert!(
        engine.lifecycle.try_lock().is_ok(),
        "a pass took lifecycle on a stale step-0 decision"
    );
    assert!(
        took.try_recv().is_err(),
        "a pass took lifecycle on a stale step-0 decision"
    );
    assert!(went_idle, "the runner went idle");
}

/// A tick holds lifecycle quietly while an identity-less fence completes; the
/// completion's pass loses lifecycle to it. The tick's release returns that
/// kick, so the fence is finalized with no second tick or waiter.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_kick_lost_to_the_tick_is_returned_on_release() {
    let (engine, _, server) = setup();
    let (mut observer, _) = observe(&server).await;
    let (entered, resume) = hold_after_snapshot(&engine, None);
    let commit = {
        let _lifecycle = engine.lifecycle.lock().await;
        install_fence(&engine)
    };
    reached(entered).await;
    resume_until_idle(&engine, resume).await;

    let (ticking, tick_go) = arm(&engine.runner.seams.tick_holding);
    let tick = std::thread::spawn({
        let engine = Arc::clone(&engine);
        move || engine.session_retirement_tick()
    });
    reached(ticking).await;
    let idle = engine.runner.acked.notified();
    tokio::pin!(idle);
    idle.as_mut().enable();
    commit.send(()).unwrap();
    timeout(BOUND, idle)
        .await
        .expect("the completion's pass ran and lost lifecycle to the tick");
    tick_go.send(()).unwrap();
    tokio::task::spawn_blocking(move || tick.join())
        .await
        .unwrap()
        .unwrap();
    let vacant = timeout(BOUND, until(&mut observer, |frame| frame["vacant"] == true))
        .await
        .expect("the tick's release returned the kick");
    assert_view(&vacant, "idle", None, true);
}

/// A pass unwinds while another is owed, and a kick lands between its end-of-pass
/// transition and its requeue. The requeue still starts a job, so a later Stop
/// is retired, not left `retiring`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_kick_during_an_unwind_requeue_keeps_a_worker() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (parked, resume) = hold_after_snapshot(&engine, None);
    engine.runner.kick();
    reached(parked).await;
    engine.runner.kick();
    let (unwound, go) = arm(&engine.runner.seams.before_requeue);
    // The parked pass's resume is dropped: it panics and unwinds.
    drop(resume);
    reached(unwound).await;
    engine.runner.kick();
    go.send(()).unwrap();

    budget(&engine, 3_000);
    let stopped = operator
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(stopped["result"]["outcome"], "released", "{stopped}");
}

// ---- Round 4: an unwound pass, a cancelled acquire, the tick, the reload ----

/// GPT H2 / model N-3, in the only order S3 still allows: A's Stop pass waits
/// before it decides; A ends through an untargeted Stop, B starts, and B's
/// ordinary Stop times out with B retained in its slot. Resuming A's stale
/// pass cannot end the still-held B. B only ends once its own work completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_resumed_pass_never_ends_a_successors_ordinary_slot() {
    resume_with_successor_slot(false).await;
}

/// If the successor already has its own release receipt, the resumed pass may
/// reap it, but must publish only the successor's end and cause.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_resumed_pass_publishes_only_the_ready_successors_end() {
    resume_with_successor_slot(true).await;
}

async fn resume_with_successor_slot(ready_before_resume: bool) {
    let (engine, _, server) = setup();
    budget(&engine, 30_000);
    let (mut observer, _) = observe(&server).await;
    let mut operator = Peer::connect(&server).await;
    let a = start_scoped(&mut operator).await;
    timeout(BOUND, engine.runner.quiet()).await.unwrap();
    let (parked, go) = arm(&engine.runner.seams.pass_start);
    let mut stopper = Peer::connect(&server).await;
    stopper
        .send("stop", json!({"attempt_id": a, "cause": "operator"}))
        .await;
    reached(parked).await;
    assert_eq!(
        operator.call("stop", Value::Null).await["result"],
        json!({"state":"idle"})
    );
    assert_eq!(stopper.next().await["result"]["outcome"], "released");
    let ended = until(&mut observer, |frame| frame["last_end"]["stream_id"] == a).await;
    assert_end(&ended, &a, "released", "operator");

    let b = start_scoped(&mut operator).await;
    until(&mut observer, |frame| frame["stream_id"] == b).await;
    let (release, held) = oneshot::channel::<()>();
    engine.inner.lock().session.as_mut().unwrap().audio_thread =
        Some(std::thread::spawn(move || {
            let _ = held.blocking_recv();
        }));
    budget(&engine, 0);
    let timed_out = operator.call("stop", Value::Null).await;
    assert_eq!(
        timed_out["error"]["data"]["code"], "cerastream.state.stop_retiring",
        "{timed_out}"
    );
    let seen = if ready_before_resume {
        release.send(()).unwrap();
        timeout(BOUND, async {
            loop {
                let stored = engine.runner.changed.notified();
                tokio::pin!(stored);
                stored.as_mut().enable();
                if engine
                    .inner
                    .lock()
                    .retiring
                    .as_ref()
                    .is_some_and(|slot| slot.tasks_finished())
                {
                    break;
                }
                stored.await;
            }
        })
        .await
        .expect("B stored its results while A's pass was still parked");
        let seen = view(&server).await;
        go.send(()).unwrap();
        seen
    } else {
        let took = record(&engine.runner.seams.holding_step0);
        resume_until_idle(&engine, go).await;
        assert!(
            took.try_recv().is_err(),
            "the resumed pass took lifecycle for B's ordinary slot"
        );
        engine.runner.seams.holding_step0.lock().take();
        let seen = view(&server).await;
        release.send(()).unwrap();
        seen
    };
    assert_view(&seen, "stopping", Some(&b), false);
    assert_eq!(
        seen.get("last_end"),
        None,
        "B's end was published early: {seen}"
    );
    let ended = until(&mut observer, |frame| {
        assert_ne!(frame["last_end"]["stream_id"], a, "A ended twice: {frame}");
        frame["last_end"]["stream_id"] == b
    })
    .await;
    assert_end(&ended, &b, "released", "client");
    assert_eq!(
        ended["stop_settlement"],
        json!({"attempt_id": b, "outcome": "released"}),
        "{ended}"
    );
    timeout(BOUND, engine.runner.quiet()).await.unwrap();
    let later = statuses(&engine, &mut observer).await;
    assert_eq!(settlements(&later, &b), 0, "B ended twice: {later:?}");
    assert!(
        later
            .iter()
            .all(|frame| frame["last_end"]["stream_id"] != a),
        "A ended twice: {later:?}"
    );
}

/// Model N-2: the pass an accepted Stop kicked unwinds at its start. An unwind
/// that changed nothing parks (Opus finding 2); ticks leave the accepted identity
/// to the runner but retry the parked pass, which retires the stream. No Start or
/// lifecycle release helps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_pass_that_unwinds_is_requeued_and_retires_the_stop() {
    let (engine, _, server) = setup();
    budget(&engine, 3_000);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (entered, resume) = hold_after_snapshot(&engine, None);
    engine.runner.kick();
    reached(entered).await;
    resume_until_idle(&engine, resume).await;

    let parked = engine.runner.acked.notified();
    tokio::pin!(parked);
    parked.as_mut().enable();
    let (unwinding, unwound) = mpsc::channel();
    *engine.runner.seams.unwind_pass.lock() = Some(unwinding);
    let mut stopper = Peer::connect(&server).await;
    stopper
        .send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    reached(unwound).await;
    timeout(BOUND, parked)
        .await
        .expect("the unwound pass parked");
    let ticking = Arc::clone(&engine);
    tokio::task::spawn_blocking(move || {
        ticking.session_retirement_tick();
        ticking.session_retirement_tick();
    })
    .await
    .unwrap();
    let stopped = stopper.next_with_timeout(BOUND).await;
    assert_eq!(stopped["result"]["outcome"], "released", "{stopped}");
}

/// Opus finding 2: a pass that unwinds at its start every time. An unwind that
/// changed nothing parks instead of respawning back to back: the Stop's pass
/// unwinds once, its reply ends at its own deadline with `retiring`, and the next
/// tick retries the parked pass, which retires the stream with its cause.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_pass_that_always_unwinds_parks_until_the_tick() {
    let (engine, _, server) = setup();
    let (mut observer, _) = observe(&server).await;
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (entered, resume) = hold_after_snapshot(&engine, None);
    engine.runner.kick();
    reached(entered).await;
    resume_until_idle(&engine, resume).await;
    budget(&engine, 0);
    let parked = engine.runner.acked.notified();
    tokio::pin!(parked);
    parked.as_mut().enable();
    engine
        .runner
        .seams
        .unwind_every
        .store(true, Ordering::SeqCst);
    let replied = operator
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(replied["result"]["outcome"], "retiring", "{replied}");
    timeout(BOUND, parked)
        .await
        .expect("an unwind that changed nothing parked the runner");
    assert_eq!(
        engine.runner.seams.unwinds.load(Ordering::SeqCst),
        1,
        "an unwound pass respawned back to back"
    );
    engine
        .runner
        .seams
        .unwind_every
        .store(false, Ordering::SeqCst);
    let ticking = Arc::clone(&engine);
    tokio::task::spawn_blocking(move || ticking.session_retirement_tick())
        .await
        .unwrap();
    let ended = until(&mut observer, |frame| frame["last_end"]["stream_id"] == id).await;
    assert_end(&ended, &id, "released", "operator");
}

/// GPT medium 2: releasing lifecycle hands the permit to a queued acquire, so the
/// pass that release kicked loses lifecycle to it. The acquire is then dropped
/// before it yields a guard: its permit returns and its drop kicks the runner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_cancelled_lifecycle_acquire_returns_the_kick() {
    let (engine, _, server) = setup();
    budget(&engine, 3_000);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (entered, resume) = hold_after_snapshot(&engine, None);
    engine.runner.kick();
    reached(entered).await;
    resume_until_idle(&engine, resume).await;

    let held = engine.lifecycle.lock().await;
    // The Stop's pass has work and loses lifecycle to the test.
    let (entered, resume) = hold_after_snapshot(&engine, None);
    let mut stopper = Peer::connect(&server).await;
    stopper
        .send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    reached(entered).await;
    resume_until_idle(&engine, resume).await;
    let mut queued = Box::pin(engine.lifecycle.lock());
    assert!(
        timeout(Duration::ZERO, &mut queued).await.is_err(),
        "the acquire queues behind the test"
    );
    // The release hands the permit to the queued acquire; its pass loses to it.
    let (entered, resume) = hold_after_snapshot(&engine, None);
    drop(held);
    reached(entered).await;
    resume_until_idle(&engine, resume).await;
    drop(queued);
    let stopped = stopper.next_with_timeout(BOUND).await;
    assert_eq!(stopped["result"]["outcome"], "released", "{stopped}");
}

/// Defensive invariant (S3), not a production order: with an accepted current
/// identity a tick leaves even a finished fence to the runner, whose one hold
/// reaps the fence and transfers the identity together.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_tick_leaves_an_accepted_identity_to_the_runner() {
    let (engine, _, server) = setup();
    budget(&engine, 30_000);
    let (mut observer, _) = observe(&server).await;
    let (parked, go) = arm(&engine.runner.seams.pass_start);
    let commit = install_fence(&engine);
    let stored = Arc::clone(&engine.runner.changed).notified_owned();
    commit.send(()).unwrap();
    timeout(BOUND, stored)
        .await
        .expect("the fence stored its result");
    reached(parked).await;
    let legacy = crate::engine::start_attempt::LegacyStream::new().unwrap();
    let id = json!(legacy.id);
    engine.inner.lock().legacy_stream = Some(legacy);
    let mut stopper = stop_accepted(&server, &mut observer, &id).await;

    let ticking = Arc::clone(&engine);
    tokio::task::spawn_blocking(move || ticking.session_retirement_tick())
        .await
        .unwrap();
    assert!(
        engine.inner.lock().retiring.is_some(),
        "the tick reaped the fence under an accepted current identity"
    );
    go.send(()).unwrap();
    let stopped = stopper.next_with_timeout(BOUND).await;
    assert_eq!(stopped["result"]["outcome"], "released", "{stopped}");
}

/// The runner finishes an idle backend reload's fence on its own thread. The
/// reload's reply follows the vacancy that end created: when the reaper replies,
/// the Bus already holds the vacancy (base g3 relied on that order). The seam
/// records it under `inner` and never parks there.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn slice1_an_idle_reload_replies_after_its_vacancy() {
    let (engine, _, server) = setup();
    let (mut observer, _) = observe(&server).await;
    let vacant_at_reply = record(&engine.runner.seams.before_reload_reply);
    let mut reload = Peer::connect(&server).await;
    reload
        .send("reload-config", json!({"audio":{"backend":"alsa"}}))
        .await;
    let reply = reload.next().await;
    assert_eq!(reply["result"]["applies"], "next-session", "{reply}");
    assert_eq!(
        vacant_at_reply.try_recv(),
        Ok(true),
        "the reload replied before its vacancy was published"
    );
    timeout(BOUND, until(&mut observer, |frame| frame["vacant"] == true))
        .await
        .expect("the vacancy frame went out");
}
