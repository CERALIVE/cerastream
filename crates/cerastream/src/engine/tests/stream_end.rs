//! Recorded stream ends on the authority view. These replace the unpublished
//! `stop-settlement` query: each of its assertions now reads the same fact from
//! `stream_id`, `vacant` and `last_end`.

use super::lifecycle_authority::{assert_end, assert_view, observe};
use super::*;

const NEVER_SEEN: &str = "f40cf49d-8284-4fab-b1b5-91e11b77432b";

fn names(view: &Value, id: &Value) -> bool {
    view.get("stream_id") == Some(id) || view["last_end"].get("stream_id") == Some(id)
}

#[tokio::test]
async fn advertises_lifecycle_authority_and_reports_no_end_for_an_unseen_stream() {
    let (_, _, server) = setup();
    let mut peer = Peer::connect(&server).await;
    let caps = peer.call("get-capabilities", Value::Null).await;
    let features = caps["result"]["features"].as_array().unwrap();
    assert!(features.contains(&json!("lifecycle-authority")), "{caps}");
    assert!(!features.contains(&json!("stop-settlement")), "{caps}");
    let removed = peer
        .call("stop-settlement", json!({"attempt_id": NEVER_SEEN}))
        .await;
    assert_eq!(removed["error"]["code"], -32601, "{removed}");
    let view = authority_view(&server).await;
    assert_view(&view, "idle", None, true);
    assert_eq!(view.get("last_end"), None, "{view}");
    assert!(!names(&view, &json!(NEVER_SEEN)));
}

#[tokio::test]
async fn targeted_requests_require_valid_ids() {
    let (_, _, server) = setup();
    let mut peer = Peer::connect(&server).await;
    for (method, request) in [
        ("stop", json!({"attempt_id": "invalid"})),
        ("reload-config", json!({"live_only": true})),
        (
            "reload-config",
            json!({"live_only": true, "stream_id": "invalid"}),
        ),
        (
            "subscribe-events",
            json!({"topics":["status"],"authority": true}),
        ),
    ] {
        let reply = peer.call(method, request).await;
        assert_eq!(reply["error"]["code"], -32602, "{method}: {reply}");
        assert_eq!(
            reply["error"]["data"]["code"], "cerastream.params.invalid",
            "{method}: {reply}"
        );
    }
}

#[tokio::test]
async fn the_end_follows_the_stream_past_stop_and_until_the_next_identity() {
    let mut pending = PendingStop::hold(false).await;
    assert_view(
        &authority_view(&pending.server).await,
        "streaming",
        Some(&pending.id),
        false,
    );
    pending.expect_pending(0).await;
    assert_view(
        &authority_view(&pending.server).await,
        "stopping",
        Some(&pending.id),
        false,
    );

    pending.release.send(()).unwrap();
    let terminal = terminal_edge(&pending.engine, &mut pending.observer).await;
    assert_eq!(terminal["stop_settlement"]["attempt_id"], pending.id);
    let idle = authority_view(&pending.server).await;
    assert_view(&idle, "idle", None, true);
    assert_end(&idle, &pending.id, "released", "client");

    let mut successor_peer = Peer::connect(&pending.server).await;
    let successor = successor_peer.prepare().await;
    let reply = successor_peer.call("start", start_with(&successor)).await;
    assert_eq!(reply["result"]["attempt_id"], successor, "{reply}");
    let live = authority_view(&pending.server).await;
    assert_view(&live, "streaming", Some(&successor), false);
    assert_eq!(
        live.get("last_end"),
        None,
        "a new identity clears the end: {live}"
    );
    assert_eq!(
        pending.operator.call("stop", Value::Null).await["result"]["state"],
        "idle"
    );
}

#[tokio::test]
async fn a_snapshot_never_mixes_an_end_with_a_successor_fence() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = operator.prepare().await;
    assert_eq!(
        operator.call("start", start_with(&id)).await["result"]["attempt_id"],
        id
    );
    assert_eq!(
        operator.call("stop", Value::Null).await["result"]["state"],
        "idle"
    );
    assert_end(&authority_view(&server).await, &id, "released", "client");

    let successor = operator.prepare().await;
    let (resume, held) = oneshot::channel();
    let (entered, observed) = oneshot::channel();
    *engine.start_commit_barrier.lock() = Some((entered, held));
    operator.send("start", start_with(&successor)).await;
    timeout(Duration::from_secs(5), observed)
        .await
        .unwrap()
        .unwrap();
    let fenced = authority_view(&server).await;
    assert_view(&fenced, "starting", Some(&successor), false);
    assert_eq!(fenced.get("last_end"), None, "{fenced}");
    resume.send(()).unwrap();
    assert_eq!(operator.next().await["result"]["attempt_id"], successor);
    assert_view(
        &authority_view(&server).await,
        "streaming",
        Some(&successor),
        false,
    );
    assert_eq!(
        operator.call("stop", Value::Null).await["result"]["state"],
        "idle"
    );
}

#[tokio::test]
async fn a_held_owner_stays_named_when_a_transaction_projects_idle() {
    let pending = after_transition::change_config_timeout(false).await;
    let view = authority_view(&pending.server).await;
    assert_view(&view, "idle", Some(&pending.id), false);
    assert!(!names(&view, &json!(NEVER_SEEN)));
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

    assert_view(&authority_view(&server).await, "idle", None, false);
    assert_start_fenced(&mut reader).await;
    resume.send(()).unwrap();
    assert_eq!(reload.next().await["result"]["applies"], "next-session");
    assert_view(&authority_view(&server).await, "idle", None, true);
}

#[tokio::test]
async fn an_unscoped_start_is_named_before_its_session_is_installed() {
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
    operator
        .send("start", serde_json::to_value(race_start_params()).unwrap())
        .await;
    timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();

    let starting = authority_view(&server).await;
    let id = starting["stream_id"].clone();
    assert!(id.is_string(), "{starting}");
    assert_view(&starting, "starting", Some(&id), false);
    release.send(()).unwrap();
    let started = operator.next().await;
    assert_eq!(started["result"]["state"], "streaming", "{started}");
    assert_eq!(
        started["result"].get("attempt_id"),
        None,
        "reply unchanged: {started}"
    );
    // The identity named before the session existed is the one that went live.
    assert_view(
        &authority_view(&server).await,
        "streaming",
        Some(&id),
        false,
    );
    assert_eq!(
        operator.call("stop", Value::Null).await["result"]["state"],
        "idle"
    );
    let idle = authority_view(&server).await;
    assert_view(&idle, "idle", None, true);
    assert_end(&idle, &id, "released", "client");
}

#[tokio::test]
async fn a_failed_retirement_worker_is_recorded_as_quarantined() {
    let mut pending = PendingStop::hold(true).await;
    pending.expect_pending(0).await;
    pending.release.send(()).unwrap();
    let terminal = terminal_edge(&pending.engine, &mut pending.observer).await;
    assert_eq!(terminal["stop_settlement"]["attempt_id"], pending.id);
    let view = authority_view(&pending.server).await;
    assert_view(&view, "stopping", Some(&pending.id), false);
    assert_end(&view, &pending.id, "quarantined", "client");
}

#[tokio::test]
async fn every_end_is_recorded_once_and_a_later_reaper_pass_adds_none() {
    let (engine, _, server) = setup();
    let (mut observer, _) = observe(&server).await;
    let mut peer = Peer::connect(&server).await;
    let mut last = Value::Null;
    for _ in 0..17 {
        let id = peer.prepare().await;
        let start = peer.call("start", start_with(&id)).await;
        assert_eq!(start["result"]["attempt_id"], id, "{start}");
        let stop = peer.call("stop", Value::Null).await;
        assert_eq!(stop["result"]["state"], "idle", "{stop}");
        // A later reaper pass over an already-cleared slot must not record it again.
        engine.session_retirement_tick();
        let frames = statuses(&engine, &mut observer).await;
        let ends: Vec<_> = frames
            .iter()
            .filter(|frame| frame["state"] == "idle" && frame["vacant"] == true)
            .collect();
        assert_eq!(ends.len(), 1, "one end per stream: {frames:?}");
        assert_end(ends[0], &id, "released", "client");
        last = id;
    }
    assert_end(&authority_view(&server).await, &last, "released", "client");
    engine.session_retirement_tick();
    assert!(statuses(&engine, &mut observer).await.is_empty());
}

#[tokio::test]
async fn the_view_answers_on_another_socket_before_stop_replies() {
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
        reply = operator.next() => panic!("Stop replied before the view was read: {reply}"),
        () = async {
            entered.notified().await;
            assert_view(&authority_view(&server).await, "stopping", Some(&id), false);
        } => (),
        result = &mut watchdog => panic!("the view did not answer while Stop was in flight: {result:?}"),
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
