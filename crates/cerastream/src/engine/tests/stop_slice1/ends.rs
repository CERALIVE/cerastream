//! End claims and their publication: the claim gap, unwound ends, duplicates.

use std::future::Future;
use std::pin::Pin;

use super::*;

/// The end's publication unwinds right after its Bus commit, inside a lifecycle
/// holder's reap, so no runner pass, tick or admission can resume it while the
/// test keeps lifecycle. A Stop accepted before the claim waits; a new Stop in the
/// gap replies `retiring` at its own deadline; the resumed publication releases
/// the first and sends no second end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_stop_in_the_claim_gap_waits_and_the_end_publishes_once() {
    let pending = PendingStop::hold(false).await;
    let engine = Arc::clone(&pending.engine);
    budget(&engine, 30_000);
    let (mut observer, _) = observe(&pending.server).await;
    let mut operator = pending.operator;
    let mut gap = Peer::connect(&pending.server).await;
    let id = pending.id.clone();
    operator
        .send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    until(&mut observer, |frame| frame["state"] == "stopping").await;

    let lifecycle = engine.lifecycle.lock().await;
    pending.release.send(()).unwrap();
    let (committed, _at_commit) = mpsc::channel();
    *engine.runner.seams.fail_after_commit.lock() = Some(committed);
    // Reap as this lifecycle holder, as an ordinary Stop's waiter does, until
    // the end's publication unwinds after its commit.
    timeout(BOUND, async {
        loop {
            let stored = Arc::clone(&engine.runner.changed).notified_owned();
            let reap = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut inner = engine.inner.lock();
                engine.reap_session_retirement(&mut inner);
            }));
            if reap.is_err() {
                return;
            }
            stored.await;
        }
    })
    .await
    .expect("the end was claimed and its publication unwound");
    let end = until(&mut observer, |frame| frame["last_end"]["stream_id"] == id).await;
    assert_eq!(end["stop_settlement"]["attempt_id"], id, "{end}");
    // While the end resumes, authority frames keep the view its publication
    // committed: the run-loop backstop does not bring the released identity back.
    engine.authority_tick();
    let resumed = statuses(&engine, &mut observer).await;
    assert!(
        resumed
            .iter()
            .all(|frame| frame.get("stream_id") != Some(&id)),
        "the released identity reappeared: {resumed:?}"
    );

    budget(&engine, 50);
    let in_gap = gap
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(in_gap["result"]["outcome"], "retiring", "{in_gap}");
    assert_eq!(in_gap["result"]["state"], "stopping", "{in_gap}");

    drop(lifecycle);
    let first = operator.next().await;
    assert_eq!(first["result"]["outcome"], "released", "{first}");
    let after = statuses(&engine, &mut observer).await;
    assert_eq!(
        settlements(&after, &id),
        0,
        "a second end was sent: {after:?}"
    );
    assert_end(&view(&pending.server).await, &id, "released", "operator");
}

/// A legacy duplicate during the handoff reads the record and changes nothing;
/// the first Stop gets `released`; after the end a Stop finds `not_target`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_legacy_duplicate_during_and_after_the_handoff_is_inert() {
    let (engine, _, server) = setup();
    budget(&engine, 30_000);
    let mut operator = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut operator).await;
    let (release, held) = oneshot::channel::<()>();
    engine.inner.lock().session.as_mut().unwrap().audio_thread =
        Some(std::thread::spawn(move || {
            let _ = held.blocking_recv();
        }));
    let (mut observer, _) = observe(&server).await;
    let mut duplicate = Peer::connect(&server).await;
    operator
        .send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    until(&mut observer, |frame| frame["state"] == "stopping").await;

    let during = duplicate
        .call("stop", json!({"attempt_id": id, "cause": "reconfigure"}))
        .await;
    assert_eq!(during["result"]["outcome"], "retiring", "{during}");
    assert_eq!(during["result"]["state"], "stopping", "{during}");
    assert!(
        statuses(&engine, &mut observer).await.is_empty(),
        "a duplicate has no effect"
    );
    release.send(()).unwrap();
    let first = operator.next().await;
    assert_eq!(first["result"]["outcome"], "released", "{first}");
    let after = duplicate
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(after["result"]["outcome"], "not_target", "{after}");
    assert_end(&view(&server).await, &id, "released", "operator");
}

type StartFuture<'a> = Pin<
    Box<
        dyn Future<Output = Result<cerastream_ipc::messages::StartResult, EngineError>> + Send + 'a,
    >,
>;

/// A legacy Start A fails its connect and ends with no slot; its publication
/// unwinds right after the Bus commit, so the ledger's pending end is A's only
/// owner. Start B was already queued on lifecycle, so it, not the runner, gets
/// lifecycle when A unwinds. A Stop for A returns through A's pending end, and
/// B's admission finishes A's end before B is admitted.
async fn unwound_end_finished_before_admission(scoped_b: bool) {
    let (engine, server, gate) = gated_setup(1, &[1]);
    let (committed, _at_commit) = mpsc::channel();
    *engine.runner.seams.fail_after_commit.lock() = Some(committed);
    let a = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move { engine.start_impl(race_start_params()).await }
    });
    entered(&gate).await;
    let mut operator = Peer::connect(&server).await;
    let mut b: StartFuture<'_> = if scoped_b {
        let id: StartAttemptId = serde_json::from_value(operator.prepare().await).unwrap();
        let connection = engine.inner.lock().reservations.connection_for_test(&id);
        Box::pin(engine.start_attempt_impl(race_start_params(), id, connection, None))
    } else {
        Box::pin(engine.start_impl(race_start_params()))
    };
    assert!(
        timeout(Duration::ZERO, &mut b).await.is_err(),
        "B queues on lifecycle behind A"
    );
    let (commit_entered, at_commit) = oneshot::channel::<()>();
    let (commit_resume, commit_held) = oneshot::channel::<()>();
    *engine.start_commit_barrier.lock() = Some((commit_entered, commit_held));
    gate.release.send(()).unwrap();
    assert!(a.await.unwrap_err().is_panic(), "A's end unwound");
    let ended = engine.inner.lock().last_end.clone().expect("A's end");
    let a = serde_json::to_value(&ended.stream_id).unwrap();

    let mut stop_a = Box::pin(engine.stop_impl(targeted(&a, StopCause::Operator)));
    assert!(
        timeout(Duration::ZERO, &mut stop_a).await.is_err(),
        "a Stop for A waits on A's pending end"
    );
    tokio::select! {
        biased;
        _ = &mut b => panic!("B finished before its commit barrier"),
        reached_commit = at_commit => reached_commit.expect("B reached its commit barrier"),
    }
    // B is admitted and holds lifecycle: only its admission could have finished A.
    let stopped = timeout(Duration::ZERO, &mut stop_a)
        .await
        .expect("A's end finished before B's admission")
        .unwrap();
    assert_eq!(stopped.outcome, Some(TargetedStopOutcome::Released));
    commit_resume.send(()).unwrap();
    b.await.expect("B streams");
    assert_eq!(view(&server).await["state"], "streaming");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_an_unwound_no_slot_end_is_found_and_finished_before_admission() {
    unwound_end_finished_before_admission(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_an_unwound_no_slot_end_is_finished_before_a_scoped_admission() {
    unwound_end_finished_before_admission(true).await;
}

/// Two identities end back to back and the first publication unwinds: the
/// second end publishes the first before it claims its own, so none is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn slice1_a_second_end_publishes_the_pending_first_one() {
    let (engine, _, _server) = setup();
    let record = |id: &str| StopRecord::new(serde_json::from_value(json!(id)).unwrap(), false);
    let a = record("6a3f0d6e-0d4b-4a4e-9c55-0f6b2d1e7a01");
    let b = record("6a3f0d6e-0d4b-4a4e-9c55-0f6b2d1e7a02");
    let end = |record: &Arc<StopRecord>| {
        let mut inner = engine.inner.lock();
        let identity = (Arc::clone(record), 0);
        engine.end_identity(
            &mut inner,
            identity,
            StopOutcome::Released,
            false,
            crate::engine::stop_ledger::Holder::KeptSlot,
            |_, _| None,
        )
    };
    let (committed, _at_commit) = mpsc::channel();
    *engine.runner.seams.fail_after_commit.lock() = Some(committed);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| end(&a)));
    assert!(unwound.is_err(), "A's publication unwound");
    assert!(end(&b), "B's end is claimed");
    assert_eq!(
        a.published(),
        Some(StopOutcome::Released),
        "A's end was lost"
    );
    assert_eq!(b.published(), Some(StopOutcome::Released));
}

/// A legacy stream's Apply times out tearing it down: base Idle is published
/// with the stream still in its slot. A targeted Stop adopts it and projects
/// Stopping; its release fails, and the RPC and the authority view agree.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_retained_legacy_apply_failure_reads_stopping_once_targeted() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut operator).await;
    let (release, held) = oneshot::channel::<()>();
    engine.inner.lock().session.as_mut().unwrap().audio_thread =
        Some(std::thread::spawn(move || {
            if held.blocking_recv().is_ok() {
                panic!("injected teardown worker failure");
            }
        }));
    budget(&engine, 0);
    let change = operator
        .call("change-config", json!({"resolution":"1280x720"}))
        .await;
    assert_eq!(change["result"]["phase"], "rollback_failed", "{change}");
    assert_view(&view(&server).await, "idle", Some(&id), false);

    budget(&engine, 30_000);
    let (mut observer, _) = observe(&server).await;
    let mut stopper = Peer::connect(&server).await;
    stopper
        .send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    until(&mut observer, |frame| frame["stop_cause"] == "operator").await;
    release.send(()).unwrap();
    let stopped = stopper.next_with_timeout(BOUND).await;
    assert_eq!(
        stopped["result"],
        json!({"state":"stopping","attempt_id":id,"outcome":"quarantined"}),
        "{stopped}"
    );
    let seen = view(&server).await;
    assert_view(&seen, "stopping", Some(&id), false);
    assert_end(&seen, &id, "quarantined", "operator");
}

/// Defensive invariant, not a production order (the identity now leaves `inner`
/// only in the step that stores its end, so this cannot lose B by construction):
/// A's end publication unwinds; B is current and ends next, and its finish of
/// A's pending end unwinds again. B is still current, not lost, and the next end
/// publishes both.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn slice1_an_end_that_unwinds_finishing_another_keeps_its_own_identity() {
    let (engine, _, _server) = setup();
    let a = StopRecord::new(
        serde_json::from_value(json!("6a3f0d6e-0d4b-4a4e-9c55-0f6b2d1e7a03")).unwrap(),
        false,
    );
    let (committed, _at_commit) = mpsc::channel();
    *engine.runner.seams.fail_after_commit.lock() = Some(committed);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut inner = engine.inner.lock();
        let identity = (Arc::clone(&a), 0);
        engine.end_identity(
            &mut inner,
            identity,
            StopOutcome::Released,
            false,
            crate::engine::stop_ledger::Holder::KeptSlot,
            |_, _| None,
        )
    }));
    assert!(unwound.is_err(), "A's publication unwound");
    let b = crate::engine::start_attempt::LegacyStream::new().unwrap();
    let b_record = Arc::clone(&b.record);
    engine.inner.lock().legacy_stream = Some(b);

    let (committed, _at_commit) = mpsc::channel();
    *engine.runner.seams.fail_after_commit.lock() = Some(committed);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut inner = engine.inner.lock();
        engine.end_current(&mut inner, None);
    }));
    assert!(unwound.is_err(), "finishing A's end unwound again");
    assert!(
        engine
            .inner
            .lock()
            .current_record()
            .is_some_and(|current| Arc::ptr_eq(current, &b_record)),
        "B left inner while A's end unwound"
    );
    engine.end_current(&mut engine.inner.lock(), None);
    assert_eq!(a.published(), Some(StopOutcome::Released));
    assert_eq!(b_record.published(), Some(StopOutcome::Released));
}

/// Model N-5 (defensive, injected fault): an end unwinds after its claim was
/// prepared and before it was committed. Nothing was claimed: the identity is
/// still current, no end is stored, and the next end publishes it once.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn slice1_a_fault_before_the_claim_keeps_the_identity_current() {
    let (engine, _, _server) = setup();
    let legacy = crate::engine::start_attempt::LegacyStream::new().unwrap();
    let record = Arc::clone(&legacy.record);
    engine.inner.lock().legacy_stream = Some(legacy);
    let (failing, _failed) = mpsc::channel();
    *engine.runner.seams.fail_before_claim.lock() = Some(failing);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        engine.end_current(&mut engine.inner.lock(), None);
    }));
    assert!(unwound.is_err(), "the end unwound before its claim");
    {
        let inner = engine.inner.lock();
        assert!(
            inner
                .current_record()
                .is_some_and(|current| Arc::ptr_eq(current, &record)),
            "the identity left inner with no stored end"
        );
        assert!(inner.stop_ledger.pending.is_none());
    }
    assert_eq!(record.published(), None);
    engine.end_current(&mut engine.inner.lock(), None);
    assert_eq!(record.published(), Some(StopOutcome::Released));
    assert!(engine.inner.lock().current_record().is_none());
}

/// GPT medium (edge builder side effect), the slot path: a released slot's end
/// unwinds between preparing and committing its claim. Its edge builder changed
/// nothing, so the end the tick then commits still carries Idle: the Bus never
/// stays stopping behind a released Stop and a vacant authority.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_fault_before_a_released_slots_claim_still_publishes_idle() {
    let (engine, _, server) = setup();
    budget(&engine, 30_000);
    let mut operator = Peer::connect(&server).await;
    let l = start_legacy(&server, &mut operator).await;
    let (mut observer, _) = observe(&server).await;
    let (failing, failed) = mpsc::channel();
    *engine.runner.seams.fail_before_claim.lock() = Some(failing);
    let (unwound, requeue) = arm(&engine.runner.seams.before_requeue);
    let mut stopper = Peer::connect(&server).await;
    stopper
        .send("stop", json!({"attempt_id": l, "cause": "client"}))
        .await;
    reached(failed).await;
    reached(unwound).await;
    let ticking = Arc::clone(&engine);
    tokio::task::spawn_blocking(move || ticking.session_retirement_tick())
        .await
        .unwrap();
    let idle = until(&mut observer, |frame| frame["state"] == "idle").await;
    assert_view(&idle, "idle", None, true);
    requeue.send(()).unwrap();
    let stopped = stopper.next_with_timeout(BOUND).await;
    assert_eq!(stopped["result"]["outcome"], "released", "{stopped}");
}

/// GPT MEDIUM (round 6): a pass takes its slot's failed task result, then
/// unwinds before the quarantine claim. Taking that result is progress the mark
/// counts, so the unwound pass requeues at once: the quarantined end is published
/// with no tick and no second kick (the slot's one task kicked once).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_an_unwind_after_taking_a_task_failure_requeues_at_once() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let l = start_legacy(&server, &mut operator).await;
    let (release, held) = oneshot::channel::<()>();
    let record = {
        let mut inner = engine.inner.lock();
        inner.session.as_mut().unwrap().audio_thread = Some(std::thread::spawn(move || {
            if held.blocking_recv().is_ok() {
                panic!("injected teardown worker failure");
            }
        }));
        let record = Arc::clone(&inner.legacy_stream.as_ref().unwrap().record);
        inner.stop_ledger.accept(&record, StopCause::Client);
        let session = inner.session.take().unwrap();
        engine.install_retirement(
            &mut inner,
            session,
            crate::engine::retirement::ReleaseAudio::KeepBackend,
        );
        engine.end_current(&mut inner, None);
        assert!(inner.current_record().is_none(), "L moved into its slot");
        record
    };
    assert_eq!(json!(record.id), l);
    let (failing, failed) = mpsc::channel();
    *engine.runner.seams.fail_before_claim.lock() = Some(failing);
    release.send(()).unwrap();
    reached(failed).await;
    timeout(BOUND, async {
        loop {
            let changed = record.changed.notified();
            if record.published() == Some(StopOutcome::Quarantined) {
                return;
            }
            changed.await;
        }
    })
    .await
    .expect("the unwound pass parked: its quarantined end waited for a tick or a kick");
}

/// N1 (round-7 review, GPT HIGH and Opus): a legacy Start fails before it builds
/// a graph. Its first section finds no Stop and projects Idle; a targeted Stop of
/// `cause` is accepted while it restores audio, and projects Stopping. The
/// section that ends the identity no longer decides that end on its own: an
/// identity owed an accepted Stop moves into the slot that proves its release.
/// The Stop is released at Idle, the end edge reads idle and vacant, and the next
/// Start is admitted. Round 6 published idle over a non-vacant engine left
/// Stopping, and refused every later Start `already_streaming`.
async fn a_stop_while_a_graphless_start_fails(cause: &str) {
    let (engine, _, server) = setup();
    budget(&engine, 30_000);
    let builds = AtomicUsize::new(0);
    engine.set_test_session_factory(Arc::new(move || {
        if builds.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(EngineError::Internal("injected build failure".into()))
        } else {
            Ok(Session::fake(Arc::new(Counting::default())))
        }
    }));
    let (between, go) = arm(&engine.runner.seams.failed_start_between);
    let (mut observer, _) = observe(&server).await;
    let mut operator = Peer::connect(&server).await;
    let l = legacy_start_until(&server, &mut operator, between).await;
    let mut stopper = Peer::connect(&server).await;
    stopper
        .send("stop", json!({"attempt_id": l, "cause": cause}))
        .await;
    let accepted = until(&mut observer, |frame| frame["stop_cause"] == cause).await;
    assert_view(&accepted, "stopping", Some(&l), false);
    go.send(()).unwrap();
    let started = operator.next().await;
    assert!(started.get("error").is_some(), "{started}");
    let stopped = stopper.next_with_timeout(BOUND).await;
    assert_eq!(stopped["result"]["outcome"], "released", "{stopped}");
    assert_eq!(stopped["result"]["state"], "idle", "{stopped}");
    let ended = until_reaping(&engine, &mut observer, |frame| {
        frame["last_end"]["stream_id"] == l
    })
    .await;
    assert_view(&ended, "idle", None, true);
    assert_end(&ended, &l, "released", cause);
    let next = operator
        .call("start", serde_json::to_value(race_start_params()).unwrap())
        .await;
    assert_eq!(
        next["result"]["state"], "streaming",
        "the next Start was not admitted: {next}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_a_client_stop_while_a_graphless_start_fails_releases_it() {
    a_stop_while_a_graphless_start_fails("client").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice1_an_operator_stop_while_a_graphless_start_fails_releases_it() {
    a_stop_while_a_graphless_start_fails("operator").await;
}
