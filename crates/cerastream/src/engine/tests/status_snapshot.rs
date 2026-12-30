use cerastream_ipc::error::{ProcessErrorCode, ProcessErrorSource};
use tokio::sync::oneshot;

use super::*;

#[path = "stop_retirement.rs"]
mod stop_retirement;
#[path = "status_subscription_mode.rs"]
mod subscription_mode;

async fn subscribe(peer: &mut Peer, params: Value) {
    let reply = peer.call("subscribe-events", params.clone()).await;
    assert_eq!(reply["result"]["subscribed"], params["topics"], "{reply}");
}

pub(super) async fn statuses(engine: &Engine, peer: &mut Peer) -> Vec<Value> {
    // Identify this marker by sequence: peers also receive earlier peers' markers.
    let marker_seq = engine.bus.get().unwrap().publish(Event::Error {
        seq: 0,
        code: ProcessErrorCode::CaptureVideoError,
        source: ProcessErrorSource::Engine,
        reason: Some("snapshot test barrier".into()),
        selected: false,
        capture_cause: None,
    });
    let mut statuses = Vec::new();
    loop {
        let event = peer.next().await;
        if event["params"]["reason"] == "snapshot test barrier" {
            if event["params"]["seq"] == marker_seq {
                return statuses;
            }
            continue;
        }
        assert_eq!(event["params"]["type"], "status", "{event}");
        statuses.push(event["params"].clone());
    }
}

fn assert_status(event: &Value, state: &str, attempt: Option<&Value>, snapshot: bool) {
    assert_eq!(event["state"], state, "{event}");
    assert_eq!(event["streaming"], state == "streaming", "{event}");
    assert_eq!(event.get("attempt_id"), attempt, "{event}");
    assert_eq!(
        event.get("snapshot").and_then(Value::as_bool),
        snapshot.then_some(true),
        "{event}"
    );
}

async fn start_request(operator: &mut Peer, scoped: bool) -> (Value, Option<Value>) {
    if scoped {
        let id = operator.prepare().await;
        (start_with(&id), Some(id))
    } else {
        (serde_json::to_value(race_start_params()).unwrap(), None)
    }
}

#[tokio::test]
async fn fresh_engine_advertises_and_hydrates_one_private_idle_status() {
    let (engine, _, server) = setup();
    let mut subscriber = Peer::connect(&server).await;
    let mut legacy = Peer::connect(&server).await;
    let mut opted_out = Peer::connect(&server).await;
    let mut other_topic = Peer::connect(&server).await;
    let caps = subscriber.call("get-capabilities", Value::Null).await;
    subscribe(&mut legacy, json!({"topics":["status","error"]})).await;
    subscribe(
        &mut opted_out,
        json!({"topics":["status","error"],"snapshot":false}),
    )
    .await;
    subscribe(
        &mut other_topic,
        json!({"topics":["error"],"snapshot":true}),
    )
    .await;
    subscribe(
        &mut subscriber,
        json!({"topics":["status","error"],"snapshot":true}),
    )
    .await;

    let observed = statuses(&engine, &mut subscriber).await;
    assert_eq!(
        observed.len(),
        1,
        "fresh engine must hydrate Idle: {observed:?}"
    );
    assert_status(&observed[0], "idle", None, true);
    assert_eq!(observed[0].get("active_encode"), None);
    assert!(statuses(&engine, &mut legacy).await.is_empty());
    assert!(statuses(&engine, &mut opted_out).await.is_empty());
    assert!(statuses(&engine, &mut other_topic).await.is_empty());
    assert!(
        caps["result"]["features"]
            .as_array()
            .unwrap()
            .contains(&json!("status-snapshot")),
        "{caps}"
    );
}

#[tokio::test]
async fn subscribe_during_start_delivers_starting_then_commit_and_hydrates_streaming() {
    for scoped in [true, false] {
        subscribe_during_start(scoped).await;
    }
}

async fn subscribe_during_start(scoped: bool) {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let mut early = Peer::connect(&server).await;
    let mut late = Peer::connect(&server).await;
    let (params, attempt) = start_request(&mut operator, scoped).await;
    let (release, wait) = oneshot::channel();
    let entered = Arc::new(Notify::new());
    let transport = Arc::new(GatedConnect {
        entered: entered.clone(),
        release: parking_lot::Mutex::new(Some(wait)),
        closed: Arc::new(AtomicUsize::new(0)),
    });
    engine.set_test_session_factory(Arc::new(move || Ok(Session::fake(transport.clone()))));
    operator.send("start", params).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    subscribe(
        &mut early,
        json!({"topics":["status","error"],"snapshot":true}),
    )
    .await;
    release.send(()).unwrap();
    let started = operator.next().await;
    assert_eq!(started["result"]["state"], "streaming", "{started}");
    assert_eq!(started["result"].get("attempt_id"), attempt.as_ref());
    subscribe(
        &mut late,
        json!({"topics":["status","error"],"snapshot":true}),
    )
    .await;
    let during = statuses(&engine, &mut early).await;
    let after = statuses(&engine, &mut late).await;
    engine.shutdown().await;

    assert_eq!(during.len(), 2, "{during:?}");
    assert_status(&during[0], "starting", attempt.as_ref(), true);
    assert_status(&during[1], "streaming", attempt.as_ref(), false);
    assert!(during[0]["seq"].as_u64().unwrap() < during[1]["seq"].as_u64().unwrap());
    assert_eq!(after.len(), 1, "{after:?}");
    assert_status(&after[0], "streaming", attempt.as_ref(), true);
}

#[tokio::test]
async fn subscribe_during_stop_delivers_stopping_then_idle_without_replaying_start() {
    for scoped in [true, false] {
        subscribe_during_stop(scoped).await;
    }
}

async fn subscribe_during_stop(scoped: bool) {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let mut subscriber = Peer::connect(&server).await;
    let mut legacy = Peer::connect(&server).await;
    let (params, attempt) = start_request(&mut operator, scoped).await;
    let (release, wait) = oneshot::channel();
    let entered = Arc::new(Notify::new());
    let transport = Arc::new(GatedRetire(GatedConnect {
        entered: entered.clone(),
        release: parking_lot::Mutex::new(Some(wait)),
        closed: Arc::new(AtomicUsize::new(0)),
    }));
    engine.set_test_session_factory(Arc::new(move || Ok(Session::fake(transport.clone()))));
    subscribe(&mut legacy, json!({"topics":["status","error"]})).await;
    let started = operator.call("start", params).await;
    assert_eq!(started["result"]["state"], "streaming", "{started}");
    assert_eq!(started["result"].get("attempt_id"), attempt.as_ref());
    operator.send("stop", Value::Null).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    subscribe(
        &mut subscriber,
        json!({"topics":["status","error"],"snapshot":true}),
    )
    .await;
    // A delayed status from before retirement must not supersede Stopping.
    // It still reaches legacy clients, which keep the historical feed intact.
    engine
        .bus
        .get()
        .unwrap()
        .publish(Event::status(StreamState::Streaming, true, None));
    release.send(()).unwrap();
    assert_eq!(operator.next().await["result"]["state"], "idle");
    let during = statuses(&engine, &mut subscriber).await;
    let unhydrated = statuses(&engine, &mut legacy).await;

    assert_eq!(during.len(), 2, "{during:?}");
    assert_status(&during[0], "stopping", attempt.as_ref(), true);
    assert_status(&during[1], "idle", None, false);
    assert!(during[0]["seq"].as_u64().unwrap() < during[1]["seq"].as_u64().unwrap());
    assert_eq!(unhydrated.len(), 5, "{unhydrated:?}");
    for (event, (state, attempt)) in unhydrated.iter().zip([
        ("starting", attempt.as_ref()),
        ("streaming", attempt.as_ref()),
        ("stopping", attempt.as_ref()),
        ("streaming", None),
        ("idle", None),
    ]) {
        assert_status(event, state, attempt, false);
        assert_eq!(event.get("stop_settlement"), None);
    }
    assert_eq!(
        unhydrated
            .iter()
            .map(|event| event["seq"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [0, 1, 2, 3, 4],
    );
}
