use crate::engine::change_policy::ChangeDeadlines;

use super::*;

#[path = "stop_retirement_after_transition.rs"]
mod after_transition;
#[path = "lifecycle_authority.rs"]
mod lifecycle_authority;
#[path = "live_reload.rs"]
mod live_reload;
#[path = "stream_end.rs"]
mod stream_end;

const TOPICS: [&str; 2] = ["status", "error"];

struct PendingStop {
    engine: Arc<Engine>,
    probe: LifecycleProbe,
    server: Server,
    operator: Peer,
    observer: Peer,
    id: Value,
    release: oneshot::Sender<()>,
}

impl PendingStop {
    async fn hold(quarantine: bool) -> Self {
        let (engine, probe, server) = setup();
        let mut observer = Peer::connect(&server).await;
        let operator = Peer::connect(&server).await;
        let id = observer.prepare().await;
        let started = observer.call("start", start_with(&id)).await;
        assert_eq!(started["result"]["attempt_id"], id, "{started}");
        subscribe(&mut observer, json!({"topics":TOPICS,"snapshot":true})).await;
        let streaming = observer.next().await;
        assert_status(&streaming["params"], "streaming", Some(&id), true);

        // Hold an existing joined worker; dropping the sender also unblocks it
        // on assertion failure. A failed join makes retained teardown fail closed.
        let (release, held) = oneshot::channel();
        engine.inner.lock().session.as_mut().unwrap().audio_thread =
            Some(std::thread::spawn(move || {
                if held.blocking_recv().is_ok() {
                    assert!(!quarantine, "injected teardown worker failure");
                }
            }));

        Self {
            engine,
            probe,
            server,
            operator,
            observer,
            id,
            release,
        }
    }

    async fn expect_pending(&mut self, first_budget_ms: u64) {
        // The socket guard expires first if retry restarts a teardown wait.
        for teardown_ms in [first_budget_ms, 30_000] {
            self.engine.set_change_deadlines(ChangeDeadlines {
                teardown_ms,
                ..ChangeDeadlines::PRODUCTION
            });
            let reply = self.operator.call("stop", Value::Null).await;
            assert_eq!(
                reply["error"]["data"],
                json!({"code":"cerastream.state.stop_retiring","attempt_id":self.id}),
                "ordinary Stop crossing its deadline: {reply}"
            );
            assert_eq!(reply["error"]["code"], -32010, "{reply}");
            assert_eq!(reply.get("result"), None, "{reply}");
        }
        assert_eq!(self.probe.stopped.load(Ordering::SeqCst), 0);
        assert_start_fenced(&mut self.operator).await;
        let events = statuses(&self.engine, &mut self.observer).await;
        assert_eq!(events.len(), 1, "Stop retry duplicated an edge: {events:?}");
        assert_status(&events[0], "stopping", Some(&self.id), false);
        assert_eq!(events[0].get("stop_settlement"), None);
    }
}

async fn assert_start_fenced(peer: &mut Peer) {
    let replacement = peer
        .call("start", serde_json::to_value(race_start_params()).unwrap())
        .await;
    assert_eq!(
        replacement["error"]["data"]["code"], "cerastream.state.already_streaming",
        "{replacement}"
    );
}

async fn terminal_edge(engine: &Engine, observer: &mut Peer) -> Value {
    let mut tick = tokio::time::interval(Duration::from_millis(2));
    let next = observer.next();
    tokio::pin!(next);
    loop {
        tokio::select! {
            event = &mut next => return event["params"].clone(),
            _ = tick.tick() => engine.session_retirement_tick(),
        }
    }
}

async fn hydrate_after_heartbeat(
    server: &Server,
    observer: &mut Peer,
    engine: &Engine,
    heartbeat: Event,
) -> Value {
    let heartbeat_seq = engine.bus.get().unwrap().publish(heartbeat);
    let frame = observer.next().await;
    assert_eq!(frame["params"]["seq"], heartbeat_seq + 1, "{frame}");
    assert_eq!(frame["params"].get("stop_settlement"), None, "{frame}");
    let mut late = Peer::connect(server).await;
    subscribe(&mut late, json!({"topics":TOPICS,"snapshot":true})).await;
    late.next().await["params"].clone()
}

#[tokio::test]
async fn ordinary_stop_publishes_matching_release_until_replacement_ownership() {
    let mut pending = PendingStop::hold(false).await;
    pending.expect_pending(0).await;
    assert_release(pending).await;
}

async fn assert_release(pending: PendingStop) {
    let PendingStop {
        engine,
        probe,
        server,
        mut operator,
        mut observer,
        id,
        release,
    } = pending;
    release.send(()).unwrap();
    let terminal = terminal_edge(&engine, &mut observer).await;
    let settled = json!({"attempt_id":id,"outcome":"released"});
    assert_status(&terminal, "idle", None, false);
    assert_eq!(terminal["stop_settlement"], settled);
    assert_eq!(probe.stopped.load(Ordering::SeqCst), 1);
    assert_eq!(
        operator.call("stop", Value::Null).await["result"],
        json!({"state":"idle"})
    );
    let late = hydrate_after_heartbeat(
        &server,
        &mut observer,
        &engine,
        Event::status(StreamState::Idle, false, None),
    )
    .await;
    assert_status(&late, "idle", None, true);
    assert_eq!(late["stop_settlement"], settled);
    assert!(statuses(&engine, &mut observer).await.is_empty());
    assert_eq!(probe.stopped.load(Ordering::SeqCst), 1);

    // A new, unscoped owner also invalidates the receipt at its Starting edge.
    let (start, _) = start_request(&mut operator, false).await;
    let (resume, held) = oneshot::channel();
    let (entered, observed) = oneshot::channel();
    *engine.start_commit_barrier.lock() = Some((entered, held));
    operator.send("start", start).await;
    timeout(Duration::from_secs(5), observed)
        .await
        .unwrap()
        .unwrap();
    let starting = observer.next().await;
    assert_status(&starting["params"], "starting", None, false);
    assert_eq!(starting["params"].get("stop_settlement"), None);
    let mut late = Peer::connect(&server).await;
    subscribe(&mut late, json!({"topics":TOPICS,"snapshot":true})).await;
    let snapshot = late.next().await;
    assert_status(&snapshot["params"], "starting", None, true);
    assert_eq!(snapshot["params"].get("stop_settlement"), None);
    resume.send(()).unwrap();
    assert_eq!(operator.next().await["result"]["state"], "streaming");
    let streaming = late.next().await;
    assert_status(&streaming["params"], "streaming", None, false);
    assert_eq!(streaming["params"].get("stop_settlement"), None);
    assert_eq!(
        operator.call("stop", Value::Null).await["result"],
        json!({"state":"idle"})
    );
}

#[tokio::test]
async fn ordinary_stop_publishes_and_latches_late_quarantine_without_idle() {
    let mut pending = PendingStop::hold(true).await;
    pending.expect_pending(0).await;
    assert_quarantine(pending).await;
}

#[test]
fn ordinary_stop_reaps_completed_quarantine_without_supervision_tick() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("retirement test runtime");
    runtime.block_on(async {
        let mut pending = PendingStop::hold(true).await;
        pending.expect_pending(0).await;
        // Prevent the asynchronous publisher from claiming the result before
        // the repeat Stop can adopt it. No supervision tick runs.
        let lifecycle = pending.engine.lifecycle.lock().await;
        pending.release.send(()).unwrap();
        // Observe the stored native result without running the reaper.
        timeout(Duration::from_secs(5), async {
            loop {
                let changed = pending.engine.runner.changed.notified();
                if pending
                    .engine
                    .inner
                    .lock()
                    .retiring
                    .as_ref()
                    .unwrap()
                    .tasks_finished()
                {
                    break;
                }
                changed.await;
            }
        })
        .await
        .expect("native retirement did not store its results");
        assert_eq!(pending.probe.stopped.load(Ordering::SeqCst), 1);
        lifecycle_authority::assert_view(
            &authority_view(&pending.server).await,
            "stopping",
            Some(&pending.id),
            false,
        );
        assert!(statuses(&pending.engine, &mut pending.observer)
            .await
            .is_empty());

        drop(lifecycle);
        assert_quarantined_stop(&mut pending.operator).await;
        let terminal = pending.observer.next().await;
        let params = &terminal["params"];
        assert_status(params, "stopping", Some(&pending.id), false);
        assert_eq!(
            params["stop_settlement"],
            json!({"attempt_id":pending.id,"outcome":"quarantined"})
        );
        assert_start_fenced(&mut pending.operator).await;
        assert!(statuses(&pending.engine, &mut pending.observer)
            .await
            .is_empty());
        assert_eq!(pending.probe.stopped.load(Ordering::SeqCst), 1);
    });
}

async fn assert_quarantined_stop(operator: &mut Peer) {
    let stop = operator.call("stop", Value::Null).await;
    assert_eq!(
        stop["error"]["code"], -32603,
        "ordinary Stop must report quarantine, not pending: {stop}"
    );
    assert_eq!(stop["error"]["data"], json!({"code":"cerastream.internal"}));
    assert_eq!(stop.get("result"), None, "{stop}");
}

async fn assert_quarantine(pending: PendingStop) {
    let PendingStop {
        engine,
        server,
        mut operator,
        mut observer,
        id,
        release,
        ..
    } = pending;
    release.send(()).unwrap();
    let terminal = terminal_edge(&engine, &mut observer).await;
    let settled = json!({"attempt_id":id,"outcome":"quarantined"});
    assert_status(&terminal, "stopping", Some(&id), false);
    assert_eq!(terminal["stop_settlement"], settled);
    assert_quarantined_stop(&mut operator).await;
    assert_start_fenced(&mut operator).await;
    engine.session_retirement_tick();
    let late = hydrate_after_heartbeat(
        &server,
        &mut observer,
        &engine,
        Event::status(StreamState::Stopping, false, None)
            .with_attempt(Some(serde_json::from_value(id.clone()).unwrap())),
    )
    .await;
    assert_status(&late, "stopping", Some(&id), true);
    assert_eq!(late["stop_settlement"], settled);
    assert!(statuses(&engine, &mut observer).await.is_empty());
    assert!(!engine.watchdog_healthy());
}
