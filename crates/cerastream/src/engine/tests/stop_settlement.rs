use super::*;

const NEVER_SEEN: &str = "f40cf49d-8284-4fab-b1b5-91e11b77432b";

pub(super) async fn assert_settlement(
    peer: &mut Peer,
    id: &Value,
    (outcome, state, held): (&str, &str, bool),
) {
    let reply = peer
        .call("stop-settlement", json!({"attempt_id": id}))
        .await;
    assert_eq!(
        reply["result"],
        json!({"attempt_id": id, "outcome": outcome, "state": state, "held": held}),
        "{reply}"
    );
}

#[tokio::test]
async fn advertises_the_query_and_reports_unknown_for_an_unseen_attempt() {
    let (_, _, server) = setup();
    let mut peer = Peer::connect(&server).await;
    let caps = peer.call("get-capabilities", Value::Null).await;
    assert!(caps["result"]["features"]
        .as_array()
        .unwrap()
        .contains(&json!("stop-settlement")));
    assert_settlement(&mut peer, &json!(NEVER_SEEN), ("unknown", "idle", false)).await;
}

#[tokio::test]
async fn settlement_requires_a_valid_attempt_id() {
    let (_, _, server) = setup();
    let mut peer = Peer::connect(&server).await;
    for request in [Value::Null, json!({}), json!({"attempt_id": "invalid"})] {
        let reply = peer.call("stop-settlement", request).await;
        assert_eq!(reply["error"]["code"], -32602);
        assert_eq!(reply["error"]["data"]["code"], "cerastream.params.invalid");
    }
}

#[tokio::test]
async fn settlement_follows_the_attempt_past_stop_and_later_start() {
    let mut pending = PendingStop::hold(false).await;
    let mut reader = Peer::connect(&pending.server).await;
    assert_settlement(&mut reader, &pending.id, ("held", "streaming", true)).await;
    pending.expect_pending(0).await;
    assert_settlement(&mut reader, &pending.id, ("retiring", "stopping", true)).await;

    pending.release.send(()).unwrap();
    let terminal = terminal_edge(&pending.engine, &mut pending.observer).await;
    assert_eq!(terminal["stop_settlement"]["attempt_id"], pending.id);
    assert_settlement(&mut reader, &pending.id, ("released", "idle", false)).await;

    let mut successor_peer = Peer::connect(&pending.server).await;
    let successor = successor_peer.prepare().await;
    let reply = successor_peer.call("start", start_with(&successor)).await;
    assert_eq!(reply["result"]["attempt_id"], successor, "{reply}");
    assert_settlement(&mut reader, &pending.id, ("released", "streaming", true)).await;
    assert_settlement(&mut reader, &successor, ("held", "streaming", true)).await;
    assert_eq!(
        pending.operator.call("stop", Value::Null).await["result"]["state"],
        "idle"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settlement_snapshot_cannot_mix_idle_with_a_successor_start_fence() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let mut reader = Peer::connect(&server).await;
    let id = operator.prepare().await;
    assert_eq!(
        operator.call("start", start_with(&id)).await["result"]["attempt_id"],
        id
    );
    assert_eq!(
        operator.call("stop", Value::Null).await["result"]["state"],
        "idle"
    );

    let successor = operator.prepare().await;
    let (entered, at_snapshot) = oneshot::channel();
    let (resume, parked) = oneshot::channel();
    *engine.stop_settlement_snapshot_barrier.lock() = Some((entered, parked));
    reader
        .send("stop-settlement", json!({"attempt_id": id}))
        .await;
    timeout(Duration::from_secs(5), at_snapshot)
        .await
        .unwrap()
        .unwrap();

    let between_locks = engine.inner.try_lock().is_some();
    operator.send("start", start_with(&successor)).await;
    // If the reader yielded the state lock, force B to commit in that gap.
    // Otherwise release the snapshot first so the writer can acquire the lock.
    let committed_in_gap = if between_locks {
        let reply = operator.next().await;
        assert_eq!(reply["result"]["attempt_id"], successor);
        Some(reply)
    } else {
        None
    };
    resume.send(()).unwrap();
    let snapshot = reader.next().await;
    assert_eq!(snapshot["id"], reader.last);
    assert_eq!(
        snapshot["result"],
        json!({"attempt_id": id, "outcome": "released", "state": "idle", "held": false}),
        "{snapshot}"
    );
    let committed = match committed_in_gap {
        Some(reply) => reply,
        None => operator.next().await,
    };
    assert_eq!(committed["result"]["attempt_id"], successor);
    assert_settlement(&mut reader, &id, ("released", "streaming", true)).await;
    assert_eq!(
        operator.call("stop", Value::Null).await["result"]["state"],
        "idle"
    );
}

#[tokio::test]
async fn settlement_reports_held_resources_when_transaction_projects_idle() {
    let pending = after_transition::change_config_timeout(false).await;
    let mut reader = Peer::connect(&pending.server).await;
    assert_settlement(&mut reader, &json!(NEVER_SEEN), ("unknown", "idle", true)).await;
    assert_settlement(&mut reader, &pending.id, ("retiring", "idle", true)).await;
    pending.release.send(()).unwrap();
    timeout(Duration::from_secs(5), pending.engine.shutdown())
        .await
        .unwrap();
}

#[tokio::test]
async fn idle_audio_reload_fences_start_until_its_slot_is_reaped() {
    let (engine, _, server) = setup();
    let (entered, resume) = idle_backend_reload::hold_monitor(&engine);
    let mut reload = Peer::connect(&server).await;
    let mut reader = Peer::connect(&server).await;
    reload
        .send("reload-config", json!({"audio":{"backend":"alsa"}}))
        .await;
    timeout(Duration::from_secs(3), entered)
        .await
        .unwrap()
        .unwrap();

    let id = json!(NEVER_SEEN);
    assert_settlement(&mut reader, &id, ("unknown", "idle", true)).await;
    assert_start_fenced(&mut reader).await;
    resume.send(()).unwrap();
    assert_eq!(reload.next().await["result"]["applies"], "next-session");
    assert_settlement(&mut reader, &id, ("unknown", "idle", false)).await;
}

#[tokio::test]
async fn unscoped_start_sets_held_before_the_live_session_is_installed() {
    let (engine, probe, server) = setup();
    let (release, held) = oneshot::channel();
    let entered = Arc::new(Notify::new());
    let transport = Arc::new(GatedConnect {
        entered: entered.clone(),
        release: parking_lot::Mutex::new(Some(held)),
        closed: probe.stopped.clone(),
    });
    engine.set_test_session_factory(Arc::new(move || Ok(Session::fake(transport.clone()))));
    let mut operator = Peer::connect(&server).await;
    let mut reader = Peer::connect(&server).await;
    let id = json!(NEVER_SEEN);
    operator
        .send("start", serde_json::to_value(race_start_params()).unwrap())
        .await;
    timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();

    assert_settlement(&mut reader, &id, ("unknown", "starting", true)).await;
    release.send(()).unwrap();
    assert_eq!(operator.next().await["result"]["state"], "streaming");
    assert_eq!(
        operator.call("stop", Value::Null).await["result"]["state"],
        "idle"
    );
    assert_settlement(&mut reader, &id, ("unknown", "idle", false)).await;
}

#[tokio::test]
async fn settlement_reports_quarantine_from_the_failed_retirement_worker() {
    let mut pending = PendingStop::hold(true).await;
    pending.expect_pending(0).await;
    pending.release.send(()).unwrap();
    let terminal = terminal_edge(&pending.engine, &mut pending.observer).await;
    assert_eq!(terminal["stop_settlement"]["attempt_id"], pending.id);
    assert_settlement(
        &mut pending.operator,
        &pending.id,
        ("quarantined", "stopping", true),
    )
    .await;
}

#[tokio::test]
async fn settlement_history_keeps_the_latest_sixteen_reaped_attempts() {
    let (engine, _, server) = setup();
    let mut peer = Peer::connect(&server).await;
    let mut ids = Vec::new();
    for index in 0..17 {
        let id = peer.prepare().await;
        let start = peer.call("start", start_with(&id)).await;
        assert_eq!(start["result"]["attempt_id"], id, "{start}");
        let stop = peer.call("stop", Value::Null).await;
        assert_eq!(stop["result"]["state"], "idle", "{stop}");
        // A later reaper pass over an already-cleared slot must not record it again.
        engine.session_retirement_tick();
        ids.push(id);
        if index == 15 {
            for id in &ids {
                assert_settlement(&mut peer, id, ("released", "idle", false)).await;
            }
        }
    }
    let (oldest, retained) = ids.split_first().unwrap();
    assert_settlement(&mut peer, oldest, ("unknown", "idle", false)).await;
    for id in retained {
        assert_settlement(&mut peer, id, ("released", "idle", false)).await;
    }
}

#[tokio::test]
async fn settlement_answers_on_another_socket_before_stop_replies() {
    let (engine, probe, server) = setup();
    let (release, held) = oneshot::channel();
    let entered = Arc::new(Notify::new());
    let transport = Arc::new(GatedRetire(GatedConnect {
        entered: entered.clone(),
        release: parking_lot::Mutex::new(Some(held)),
        closed: probe.stopped.clone(),
    }));
    engine.set_test_session_factory(Arc::new(move || Ok(Session::fake(transport.clone()))));
    engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 5_000,
        ..ChangeDeadlines::PRODUCTION
    });
    let mut operator = Peer::connect(&server).await;
    let mut reader = Peer::connect(&server).await;
    let id = operator.prepare().await;
    let reply = operator.call("start", start_with(&id)).await;
    assert_eq!(reply["result"]["attempt_id"], id);

    // Keep Stop's real five-second budget frozen while comparing the wire
    // replies. The separate watchdog only fails a deadlocked test.
    let (done, watchdog) = std::sync::mpsc::channel();
    let mut watchdog =
        tokio::task::spawn_blocking(move || watchdog.recv_timeout(Duration::from_secs(5)));
    tokio::time::pause();
    operator.send("stop", Value::Null).await;
    tokio::select! {
        biased;
        reply = operator.next() => panic!("Stop replied before the settlement query: {reply}"),
        () = async {
            entered.notified().await;
            assert_settlement(&mut reader, &id, ("retiring", "stopping", true)).await;
        } => (),
        result = &mut watchdog => panic!("settlement query did not reply while Stop was in flight: {result:?}"),
    }
    done.send(()).unwrap();
    watchdog.await.unwrap().unwrap();

    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::resume();
    let reply = operator.next_with_timeout(Duration::from_secs(7)).await;
    assert_eq!(reply["error"]["code"], -32010, "{reply}");
    assert_eq!(
        reply["error"]["data"],
        json!({"code":"cerastream.state.stop_retiring","attempt_id":id})
    );
    release.send(()).unwrap();
    timeout(Duration::from_secs(5), engine.shutdown())
        .await
        .expect("test retirement did not complete");
}
