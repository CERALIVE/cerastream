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
    let commit = until(&mut observer, |frame| frame["state"] == "streaming").await;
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
