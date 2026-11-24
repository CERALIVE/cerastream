use super::*;

#[tokio::test]
async fn conflicting_status_resubscribe_retains_the_current_mode_and_feed() {
    let (engine, _, server) = setup();
    let mut legacy = Peer::connect(&server).await;
    let mut opted_in = Peer::connect(&server).await;
    let mut operator = Peer::connect(&server).await;
    // Subscriptions without status do not choose the mode for a new socket.
    subscribe(&mut opted_in, json!({"topics":["error"]})).await;
    for (peer, snapshot) in [(&mut legacy, false), (&mut opted_in, true)] {
        let params = json!({"topics":["status","error"],"snapshot":snapshot});
        subscribe(peer, params.clone()).await;
        let initial = statuses(&engine, peer).await;
        assert_eq!(initial.len(), usize::from(snapshot), "{initial:?}");
        if snapshot {
            assert_status(&initial[0], "idle", None, true);
        }

        // A same-mode replacement is still permitted, including across a
        // subscription that temporarily drops status.
        subscribe(peer, json!({"topics":["error"],"snapshot":!snapshot})).await;
        assert!(statuses(&engine, peer).await.is_empty());
        let conflict = peer
            .call(
                "subscribe-events",
                json!({"topics":["status"],"snapshot":!snapshot}),
            )
            .await;
        assert_eq!(conflict["error"]["code"], -32602, "{conflict}");
        assert_eq!(
            conflict["error"]["data"]["code"],
            "cerastream.params.invalid"
        );
        subscribe(peer, params).await;
        let replaced = statuses(&engine, peer).await;
        assert_eq!(replaced.len(), usize::from(snapshot), "{replaced:?}");
        if snapshot {
            assert_status(&replaced[0], "idle", None, true);
        }

        let conflict = peer
            .call(
                "subscribe-events",
                json!({"topics":["status"],"snapshot":!snapshot}),
            )
            .await;
        assert_eq!(conflict["error"]["code"], -32602, "{conflict}");
    }

    let (params, _) = start_request(&mut operator, false).await;
    assert_eq!(
        operator.call("start", params).await["result"]["state"],
        "streaming"
    );
    let opted = statuses(&engine, &mut opted_in).await;
    let plain = statuses(&engine, &mut legacy).await;
    engine.shutdown().await;

    for (events, first_seq) in [(&plain, 0), (&opted, 1)] {
        assert_eq!(events.len(), 2, "{events:?}");
        assert_status(&events[0], "starting", None, false);
        assert_status(&events[1], "streaming", None, false);
        assert_eq!(events[0]["seq"], first_seq);
        assert_eq!(events[1]["seq"], first_seq + 1);
    }
}
