use cerastream_ipc::bus::DEFAULT_BUS_CAPACITY;
use cerastream_ipc::messages::ChangeConfigParams;

use super::*;

fn install_encode(engine: &Engine, resolution: &'static str, frames: u64) -> Arc<AtomicU64> {
    let produced = Arc::new(AtomicU64::new(frames));
    let counter = Arc::clone(&produced);
    engine.set_test_session_factory(Arc::new(move || {
        let transport = Arc::new(BuildTransport { fail: false });
        let liveness = Arc::new(FrameLiveness::new(u64::MAX, 0));
        liveness.record(0);
        liveness.record(1);
        let mut session = Session::fake_with_gate(transport, Arc::clone(&counter), liveness);
        session.encode_resolution = resolution.into();
        Ok(session)
    }));
    produced
}

async fn refresh(peer: &mut Peer, authority: bool) -> Value {
    subscribe(
        peer,
        json!({"topics":["status"],"snapshot":true,"authority":authority}),
    )
    .await;
    let snapshot = peer.next().await["params"].clone();
    assert_eq!(snapshot["snapshot"], true, "{snapshot}");
    snapshot
}

fn assert_encode(frame: &Value, id: &Value, resolution: &str, frames: u64) {
    assert_view(frame, "streaming", Some(id), false);
    let encode = &frame["active_encode"];
    assert_eq!(encode["resolution"], resolution, "{frame}");
    assert_eq!(encode["frames_emitted"], frames, "{frame}");
    assert_eq!(encode["pipeline_playing"], true, "{frame}");
}

#[tokio::test]
async fn authority_snapshots_sample_the_exact_live_owner_on_subscribe_refresh_and_lag() {
    let (engine, _, server) = setup();
    let produced = install_encode(&engine, "1280x720", 4);
    let mut operator = Peer::connect(&server).await;
    let first = start_scoped(&mut operator).await;

    // A restarted observer has no graph telemetry cached.
    let (mut observer, initial) = observe(&server).await;
    assert_encode(&initial, &first, "1280x720", 4);
    produced.store(9, Ordering::SeqCst);
    let fresh = refresh(&mut observer, true).await;
    assert_encode(&fresh, &first, "1280x720", 9);
    assert_eq!(fresh["seq"], initial["seq"], "no lifecycle edge: {fresh}");

    let mut ordinary = Peer::connect(&server).await;
    let ordinary = refresh(&mut ordinary, false).await;
    assert_view(&ordinary, "streaming", Some(&first), false);
    assert_eq!(ordinary.get("active_encode"), None, "{ordinary}");

    let stop = operator
        .call("stop", json!({"attempt_id":first,"cause":"operator"}))
        .await;
    assert_eq!(stop["result"]["outcome"], "released", "{stop}");
    let idle = view(&server).await;
    assert_view(&idle, "idle", None, true);
    assert_eq!(idle.get("active_encode"), None, "{idle}");
    install_encode(&engine, "1920x1080", 17);
    let second = start_legacy(&server, &mut operator).await;
    assert_ne!(first, second);

    // On the current-thread runtime the server cannot drain the ring during
    // this batch. Exactly one ring's worth plus one forces the lag branch.
    engine.flood_lifecycle_for_test(DEFAULT_BUS_CAPACITY + 1);
    let resync = until(&mut observer, |frame| frame["snapshot"] == true).await;
    assert!(resync["seq"].as_u64() > fresh["seq"].as_u64(), "{resync}");
    assert_encode(&resync, &second, "1920x1080", 17);
    operator.call("stop", Value::Null).await;
}

#[tokio::test]
async fn authority_withholds_a_committed_apply_candidate_until_its_outcome_settles() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    let mut ordinary = Peer::connect(&server).await;
    refresh(&mut ordinary, false).await;

    let candidate = install_encode(&engine, "1280x720", 0);
    let mut apply = Peer::connect(&server).await;
    apply
        .send("change-config", json!({"resolution":"1280x720"}))
        .await;

    // The shared Streaming edge proves the replacement is already in inner.
    // The real Apply gate cannot settle until the test releases production.
    let commit = until(&mut observer, |frame| frame["state"] == "streaming").await;
    let ordinary_commit = until(&mut ordinary, |frame| frame["state"] == "streaming").await;
    let held = view(&server).await;
    candidate.store(7, Ordering::SeqCst);
    let reply = apply.next().await;
    assert_eq!(reply["result"]["phase"], "applied", "{reply}");

    assert_view(&commit, "streaming", Some(&id), false);
    assert_eq!(commit.get("active_encode"), None, "{commit}");
    assert_encode(&ordinary_commit, &id, "1280x720", 0);
    assert_view(&held, "streaming", Some(&id), false);
    assert_eq!(held.get("active_encode"), None, "{held}");

    let settled = refresh(&mut observer, true).await;
    assert_encode(&settled, &id, "1280x720", 7);
    operator.call("stop", Value::Null).await;
}

#[tokio::test]
async fn authority_withholds_encode_during_internal_recovery_until_its_gate_settles() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut operator).await;
    let (mut observer, _) = observe(&server).await;
    let candidate = install_encode(&engine, "1920x1080", 0);

    request_transition(&engine, TransitionKind::Suspend);
    let commit = until(&mut observer, |frame| frame["session_seq"].is_u64()).await;
    let held = view(&server).await;
    candidate.store(11, Ordering::SeqCst);
    // The recovery acquired lifecycle before publishing commit and releases
    // its change claim before returning from this successful path.
    drop(
        timeout(Duration::from_secs(5), engine.lifecycle.lock())
            .await
            .unwrap(),
    );

    assert_view(&commit, "streaming", Some(&id), false);
    assert_eq!(commit.get("active_encode"), None, "{commit}");
    assert_view(&held, "streaming", Some(&id), false);
    assert_eq!(held.get("active_encode"), None, "{held}");
    assert_encode(&refresh(&mut observer, true).await, &id, "1920x1080", 11);
    operator.call("stop", Value::Null).await;
}

#[tokio::test]
async fn dropping_apply_before_its_outcome_does_not_make_its_encode_authoritative() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    install_encode(&engine, "1280x720", 0);
    let mut change = Box::pin(engine.change_config(ChangeConfigParams {
        resolution: Some("1280x720".into()),
        ..Default::default()
    }));
    tokio::select! {
        _ = until(&mut observer, |frame| frame["state"] == "streaming") => {}
        reply = &mut change => panic!("Apply settled before the test released production: {reply:?}"),
    }
    drop(change);
    let held = view(&server).await;
    assert_view(&held, "streaming", Some(&id), false);
    assert_eq!(held.get("active_encode"), None, "{held}");
    operator.call("stop", Value::Null).await;
}

const RECOVERY: &str = "capture_transition_active";

#[tokio::test]
async fn recovery_latch_survives_subscribe_refresh_lag_and_rebuild_for_one_owner() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, initial) = observe(&server).await;
    let mut ordinary = Peer::connect(&server).await;
    let ordinary_snapshot = refresh(&mut ordinary, false).await;

    let candidate = install_encode(&engine, "1920x1080", 0);
    request_transition(&engine, TransitionKind::Suspend);
    let first = until(&mut observer, |frame| frame["state"] == "streaming").await;
    let rebuilt = if first[RECOVERY] == true {
        // Same public lifecycle state; the next Streaming edge commits the graph.
        until(&mut observer, |frame| frame["state"] == "streaming").await
    } else {
        first.clone()
    };
    let telemetry = ordinary.next().await["params"].clone();
    let subscribed_during_recovery = view(&server).await;
    let refreshed = refresh(&mut observer, true).await;

    // No observer task can run during this current-thread burst.
    engine.flood_lifecycle_for_test(DEFAULT_BUS_CAPACITY + 1);
    let lagged = until(&mut observer, |frame| frame["snapshot"] == true).await;
    candidate.store(5, Ordering::SeqCst);
    drop(
        timeout(Duration::from_secs(5), engine.lifecycle.lock())
            .await
            .unwrap(),
    );

    assert_eq!(initial[RECOVERY], false, "{initial}");
    for frame in [
        &first,
        &rebuilt,
        &subscribed_during_recovery,
        &refreshed,
        &lagged,
    ] {
        assert_view(frame, "streaming", Some(&id), false);
        assert_eq!(frame[RECOVERY], true, "{frame}");
        assert_eq!(frame.get("active_encode"), None, "{frame}");
    }
    assert!(
        lagged["seq"].as_u64() > refreshed["seq"].as_u64(),
        "{lagged}"
    );
    assert_eq!(ordinary_snapshot.get(RECOVERY), None, "{ordinary_snapshot}");
    assert_eq!(telemetry.get(RECOVERY), None, "{telemetry}");
    assert_eq!(
        telemetry["active_encode"]["capture"]["transition"]["kind"],
        "suspend"
    );

    let settled = until(&mut observer, |frame| frame[RECOVERY] == false).await;
    assert_view(&settled, "streaming", Some(&id), false);
    assert!(
        settled["seq"].as_u64() > lagged["seq"].as_u64(),
        "{settled}"
    );
    let snapshot = refresh(&mut observer, true).await;
    assert_eq!(snapshot[RECOVERY], false, "{snapshot}");
    assert_encode(&snapshot, &id, "1920x1080", 5);
    operator.call("stop", Value::Null).await;
    let successor = start_scoped(&mut operator).await;
    let snapshot = view(&server).await;
    assert_eq!(snapshot["stream_id"], successor, "{snapshot}");
    assert_eq!(snapshot[RECOVERY], false, "{snapshot}");
    operator.call("stop", Value::Null).await;
}

#[tokio::test]
async fn claim_sets_recovery_before_ordinary_status_and_early_cancel_clears_it() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    let lifecycle = engine.lifecycle.lock().await;
    request_transition(&engine, TransitionKind::Suspend);
    // The recovery cannot yet reach the ordinary transition-status publisher.
    let claimed = until(&mut observer, |frame| frame[RECOVERY] == true).await;
    assert_view(&claimed, "streaming", Some(&id), false);

    operator
        .send("stop", json!({"attempt_id":id,"cause":"operator"}))
        .await;
    let matched = until(&mut observer, |frame| frame["stop_cause"] == "operator").await;
    assert_eq!(matched[RECOVERY], true, "{matched}");
    drop(lifecycle);
    let cleared = until(&mut observer, |frame| frame[RECOVERY] == false).await;
    assert_view(&cleared, "streaming", Some(&id), false);
    assert!(
        cleared["seq"].as_u64() > matched["seq"].as_u64(),
        "{cleared}"
    );
    assert_eq!(operator.next().await["result"]["outcome"], "released");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn safe_harbor_keeps_the_latch_until_settled_encode_is_available() {
    let (engine, server, gate) = gated_setup(3, &[2]);
    let mut operator = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut operator).await;
    let (mut observer, _) = observe(&server).await;
    request_transition(&engine, TransitionKind::Suspend);
    entered(&gate).await;
    let harbor_build = view(&server).await;
    gate.release.send(()).unwrap();
    // Lifecycle unlock precedes publication of the authority cut.
    let settled = |frame: &Value| frame[RECOVERY] == false && frame["stream_id"] == id;
    let settled = timeout(Duration::from_secs(5), until(&mut observer, settled))
        .await
        .expect("Safe Harbor never cleared its recovery latch");
    assert_view(&settled, "streaming", Some(&id), false);
    let harbor = refresh(&mut observer, true).await;
    assert_encode(&harbor, &id, "640x480", 2);
    assert_eq!(harbor[RECOVERY], false, "{harbor}");
    assert_eq!(harbor_build["stream_id"], id, "{harbor_build}");
    assert_eq!(harbor_build[RECOVERY], true, "{harbor_build}");
    assert_eq!(harbor_build.get("active_encode"), None, "{harbor_build}");
    operator.call("stop", Value::Null).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_successful_apply_rollback_exposes_only_the_settled_restored_graph() {
    let (engine, server, gate) = gated_setup(3, &[2]);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    engine.known_good_tick();
    operator
        .send("change-config", json!({"resolution":"1280x720"}))
        .await;
    entered(&gate).await;
    let restoring = view(&server).await;
    gate.release.send(()).unwrap();
    let reply = operator.next().await;
    assert_eq!(reply["result"]["phase"], "reverted", "{reply}");
    let restored = view(&server).await;
    assert_encode(&restored, &id, "640x480", 2);
    assert_eq!(restored[RECOVERY], false, "{restored}");
    assert_eq!(restoring["stream_id"], id, "{restoring}");
    assert_eq!(restoring[RECOVERY], false, "{restoring}");
    assert_eq!(restoring.get("active_encode"), None, "{restoring}");
    operator.call("stop", Value::Null).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_recovery_idle_clears_the_latch_and_has_no_encode() {
    let (engine, server, gate) = gated_setup(3, &[2, 3]);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    request_transition(&engine, TransitionKind::Suspend);
    entered(&gate).await;
    let pending = view(&server).await;
    gate.release.send(()).unwrap();
    let idle = until(&mut observer, |frame| frame["state"] == "idle").await;
    let snapshot = view(&server).await;
    assert_eq!(pending["stream_id"], id, "{pending}");
    assert_eq!(pending[RECOVERY], true, "{pending}");
    for frame in [&idle, &snapshot] {
        assert_eq!(frame[RECOVERY], false, "{frame}");
        assert_eq!(frame.get("active_encode"), None, "{frame}");
    }
}
