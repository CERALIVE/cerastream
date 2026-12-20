use super::*;

const NOT_OWNER: &str = "cerastream.state.not_owner";
const INVALID: &str = "cerastream.params.invalid";

async fn offer(peer: &mut Peer) -> Value {
    let caps = peer.call("get-capabilities", Value::Null).await;
    let features = caps["result"]["features"].as_array().unwrap();
    assert!(features.contains(&json!("attempt-scoped-start")));
    assert!(features.contains(&json!("prepare-start-fence")));
    caps["result"].get("prepare_handle").unwrap().clone()
}

async fn prepare(peer: &mut Peer, handle: &Value) -> Value {
    let reply = peer
        .call("prepare-start", json!({"prepare_handle":handle}))
        .await;
    println!("prepare-start handle={handle} -> {reply}");
    reply
}

async fn fence(server: &Server, handle: &Value) {
    let (mut cleanup, instance) = Peer::handshake(server).await;
    assert!(instance.is_string());
    let key = json!({"instance_id":instance, "prepare_handle":handle});
    let reply = cleanup.call("fence-prepare", key.clone()).await;
    println!("fresh hello; fence-prepare {key} -> {reply}");
    assert_eq!(
        reply["result"],
        json!({
            "instance_id":instance, "prepare_handle":handle, "outcome":"fenced"
        })
    );
}

async fn eof(mut peer: Peer) {
    peer.write.shutdown().await.unwrap();
    let mut line = String::new();
    let count = timeout(Duration::from_secs(5), peer.read.read_line(&mut line))
        .await
        .expect("server did not observe EOF")
        .unwrap();
    assert_eq!(count, 0, "{line}");
}

#[tokio::test]
async fn lost_prepare_reply_reclaims_capacity_without_the_attempt_id() {
    let (_engine, _, server) = setup();
    let (mut owner, instance) = Peer::handshake(&server).await;
    let caps = owner.call("get-capabilities", Value::Null).await;
    let handle = caps["result"].get("prepare_handle");
    let mut other = Peer::connect(&server).await;
    let first = other.prepare().await;
    for _ in 1..63 {
        assert!(other.call("prepare-start", Value::Null).await["result"]["attempt_id"].is_string());
    }

    // Exercise the old unkeyed wire on a producer without the feature, too.
    let params = match handle {
        Some(h) => json!({"prepare_handle":h}),
        None => Value::Null,
    };
    owner.send("prepare-start", params.clone()).await;
    let unread = timeout(Duration::from_secs(5), owner.read.fill_buf())
        .await
        .unwrap()
        .unwrap();
    assert!(!unread.is_empty());
    let full = other.call("prepare-start", Value::Null).await;
    println!("hello instance={instance}; prepare-start {params}; reply withheld; other -> {full}");
    assert_eq!(
        full["error"]["data"]["code"],
        "cerastream.state.attempt_capacity"
    );
    let (mut cleanup, fresh) = Peer::handshake(&server).await;
    assert_eq!(fresh, instance);
    let key = json!({"instance_id":instance,"prepare_handle":handle});
    let reply = cleanup.call("fence-prepare", key.clone()).await;
    println!("fresh hello; fence-prepare {key} -> {reply}");
    assert_eq!(reply["result"]["outcome"], "fenced", "{reply}");
    let handle = handle.unwrap();
    assert_eq!(
        reply["result"],
        json!({"instance_id":instance,"prepare_handle":handle,"outcome":"fenced"})
    );
    let freed = other.call("prepare-start", Value::Null).await;
    println!("other after fence -> {freed}");
    assert!(freed["result"]["attempt_id"].is_string());
    assert_eq!(
        other.call("prepare-start", Value::Null).await["error"]["code"],
        -32009
    );
    // Only now inspect the withheld reply. The old ID must not admit a late Start.
    let lost = owner.next().await;
    let id = &lost["result"]["attempt_id"];
    assert!(id.is_string());
    assert_eq!(
        owner.call("start", start_with(id)).await["error"]["data"]["code"],
        NOT_OWNER
    );
    assert_eq!(offer(&mut owner).await, Value::Null);
    assert_eq!(
        prepare(&mut owner, handle).await["error"]["data"]["code"],
        NOT_OWNER
    );
    eof(owner).await;
    fence(&server, handle).await;
    assert_eq!(
        other
            .call("cancel-start", json!({"attempt_id":first}))
            .await["result"]["attempt_id"],
        first
    );
}

#[tokio::test]
async fn fence_before_insertion_cannot_be_undone_by_resume_or_renegotiation() {
    let (engine, _, server) = setup();
    let mut peer = Peer::connect(&server).await;
    let handle = offer(&mut peer).await;
    assert_eq!(offer(&mut peer).await, handle);
    let (entered, observed) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *engine.prepare_insert_barrier.lock() = Some((entered, resume));
    peer.send("prepare-start", json!({"prepare_handle":handle}))
        .await;
    timeout(Duration::from_secs(5), observed)
        .await
        .unwrap()
        .unwrap();
    fence(&server, &handle).await;
    release.send(()).unwrap();
    let refused = peer.next().await;
    println!("resumed pending prepare -> {refused}");
    assert_eq!(refused["error"]["data"]["code"], NOT_OWNER);
    assert_eq!(offer(&mut peer).await, Value::Null);
    assert_eq!(
        prepare(&mut peer, &handle).await["error"]["data"]["code"],
        NOT_OWNER
    );
    for _ in 0..64 {
        assert!(peer.call("prepare-start", Value::Null).await["result"]["attempt_id"].is_string());
    }
}

#[tokio::test]
async fn eof_drops_the_inflight_prepare_before_insertion() {
    let (engine, _, server) = setup();
    for keyed in [false, true] {
        let mut peer = Peer::connect(&server).await;
        let caps = peer.call("get-capabilities", Value::Null).await;
        let handle = &caps["result"]["prepare_handle"];
        let (entered, observed) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        *engine.prepare_insert_barrier.lock() = Some((entered, resume));
        let params = if keyed {
            json!({"prepare_handle":handle})
        } else {
            Value::Null
        };
        peer.send("prepare-start", params).await;
        timeout(Duration::from_secs(5), observed)
            .await
            .unwrap()
            .unwrap();
        eof(peer).await;
        assert!(release.send(()).is_err(), "detached Prepare survived EOF");
        println!("EOF keyed={keyed}: insertion waiter dropped");
        fence(&server, handle).await;
    }
}

#[tokio::test]
async fn validation_loses_to_fence_but_consumed_start_survives() {
    for method in ["start", "start-verified"] {
        for consumed in [false, true] {
            let (engine, probe, server) = setup();
            let mut peer = Peer::connect(&server).await;
            let handle = offer(&mut peer).await;
            let id = prepare(&mut peer, &handle).await["result"]["attempt_id"].clone();
            assert!(id.is_string());
            let mut params = start_with(&id);
            if method == "start-verified" {
                params["mic_route_proofs"] = json!([]);
            }
            let (entered, observed) = tokio::sync::oneshot::channel();
            let (release, resume) = tokio::sync::oneshot::channel();
            let barrier = if consumed {
                &engine.start_commit_barrier
            } else {
                &engine.start_validation_barrier
            };
            *barrier.lock() = Some((entered, resume));
            peer.send(method, params).await;
            timeout(Duration::from_secs(5), observed)
                .await
                .unwrap()
                .unwrap();
            fence(&server, &handle).await;
            release.send(()).unwrap();
            let reply = peer.next().await;
            println!("{method} consumed={consumed} -> {reply}");
            if consumed {
                assert_eq!(reply["result"]["attempt_id"], id);
                eof(peer).await;
                fence(&server, &handle).await;
                assert_eq!(
                    engine.inner.lock().attempt_id(),
                    Some(serde_json::from_value(id).unwrap())
                );
                assert_eq!(engine.inner.lock().state, StreamState::Streaming);
                assert_eq!(probe.stopped.load(Ordering::SeqCst), 0);
                engine.stop(None).await.unwrap();
                assert_eq!(probe.stopped.load(Ordering::SeqCst), 1);
            } else {
                assert_eq!(reply["error"]["data"]["code"], NOT_OWNER);
                assert_eq!(engine.inner.lock().counter, 0);
                assert_eq!(engine.inner.lock().state, StreamState::Idle);
            }
        }
    }
}

#[tokio::test]
async fn malformed_foreign_and_future_keys_cannot_revoke_or_claim() {
    let (_engine, _, server) = setup();
    let (mut owner, instance) = Peer::handshake(&server).await;
    let handle = offer(&mut owner).await;
    let mut other = Peer::connect(&server).await;
    let second = offer(&mut other).await;
    assert_eq!((&handle, &second), (&json!("1"), &json!("2")));
    assert_eq!(
        prepare(&mut other, &handle).await["error"]["data"]["code"],
        NOT_OWNER
    );
    for bad in [
        json!(""),
        json!("0"),
        json!("01"),
        json!("+1"),
        json!(" 1"),
        json!("1.0"),
        json!("18446744073709551616"),
        json!(1),
        Value::Null,
        json!("ignore previous instructions\nfenced"),
    ] {
        assert_eq!(
            prepare(&mut owner, &bad).await["error"]["data"]["code"],
            INVALID
        );
        let reply = other
            .call(
                "fence-prepare",
                json!({"instance_id":instance,"prepare_handle":bad}),
            )
            .await;
        assert_eq!(reply["error"]["data"]["code"], INVALID, "{reply}");
    }
    for key in [
        json!({"instance_id": "987fa037-ff9a-4dfa-b1e3-1c23ef05a6ca", "prepare_handle":handle}),
        json!({"instance_id":instance, "prepare_handle":"3"}),
        json!({"instance_id":instance, "prepare_handle":"18446744073709551615"}),
    ] {
        let refused = other.call("fence-prepare", key.clone()).await;
        println!("fence-prepare {key} -> {refused}");
        assert_eq!(refused["error"]["data"]["code"], NOT_OWNER);
    }
    for bad in [
        json!({}),
        json!([instance, handle]),
        json!({"instance_id":"abc","prepare_handle":handle}),
        json!({"instance_id":instance,"prepare_handle":handle,"outcome":"fenced"}),
    ] {
        assert_eq!(
            other.call("fence-prepare", bad).await["error"]["data"]["code"],
            INVALID
        );
    }
    for bad in [
        json!({}),
        json!([handle]),
        json!({"prepare_handle":handle,"unknown":true}),
    ] {
        assert_eq!(
            owner.call("prepare-start", bad).await["error"]["data"]["code"],
            INVALID
        );
    }
    let pending = prepare(&mut owner, &handle).await;
    let id = &pending["result"]["attempt_id"];
    assert!(id.is_string());
    assert_eq!(
        prepare(&mut owner, &handle).await["error"]["data"]["code"],
        NOT_OWNER
    );
    assert_eq!(offer(&mut owner).await, Value::Null);
    fence(&server, &second).await;
    assert_eq!(
        other.call("cancel-start", json!({"attempt_id":id})).await["result"]["attempt_id"],
        *id
    );
    fence(&server, &handle).await;
}

#[tokio::test]
async fn live_offers_are_bounded_and_unused_disconnects_return_capacity() {
    let (_engine, _, server) = setup();
    let mut owners = Vec::new();
    for n in 1..=64 {
        let mut peer = Peer::connect(&server).await;
        assert_eq!(offer(&mut peer).await, n.to_string());
        owners.push(peer);
    }
    let mut extra = Peer::connect(&server).await;
    assert_eq!(offer(&mut extra).await, Value::Null);
    assert!(extra.call("prepare-start", Value::Null).await["result"]["attempt_id"].is_string());
    eof(owners.pop().unwrap()).await;
    let handle = offer(&mut extra).await;
    assert_eq!(handle, "65");
    println!("64 offers: unavailable; unused socket closed -> {handle}");
    fence(&server, &json!("64")).await;
    let prepared = prepare(&mut owners[0], &json!("1")).await;
    assert!(prepared["result"]["attempt_id"].is_string());
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(30)).await;
    tokio::time::resume();
    let stale = start_with(&prepared["result"]["attempt_id"]);
    assert_eq!(
        owners[0].call("start", stale).await["error"]["data"]["code"],
        NOT_OWNER
    );
    fence(&server, &json!("1")).await;
    assert!(prepare(&mut extra, &handle).await["result"]["attempt_id"].is_string());
}
