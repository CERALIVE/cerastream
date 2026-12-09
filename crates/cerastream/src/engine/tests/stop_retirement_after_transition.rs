use cerastream_ipc::events::TransitionKind;

use super::*;

#[tokio::test]
async fn recovery_publishes_quarantine_while_the_meter_is_held() {
    let pending = PendingStop::hold(false).await;
    let (mut observer, _) = lifecycle_authority::observe(&pending.server).await;
    pending.engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 0,
        ..ChangeDeadlines::PRODUCTION
    });
    *pending.engine.runner.seams.retirement_limit.lock() = Some(Duration::from_secs(1));
    let (locked, entered) = oneshot::channel();
    let (unlock, held) = oneshot::channel::<()>();
    let meter = Arc::clone(&pending.engine.audio_meter);
    let holder = std::thread::spawn(move || {
        let _guard = meter.lock();
        locked.send(()).unwrap();
        let _ = held.blocking_recv();
    });
    entered.await.unwrap();
    let (mut stopping, _) = crate::engine::meter_bridge::seam::arm(&pending.engine.audio_meter);
    lifecycle_authority::request_transition(&pending.engine, TransitionKind::Suspend);
    timeout(Duration::from_secs(3), stopping.recv())
        .await
        .expect("recovery reached the meter")
        .expect("the meter entry signal");
    let retained = {
        let inner = pending.engine.inner.lock();
        inner.session.is_none() && inner.retiring.is_some()
    };
    let end = timeout(
        Duration::from_secs(3),
        lifecycle_authority::until(&mut observer, |frame| {
            frame["last_end"]["stream_id"] == pending.id
        }),
    )
    .await;
    drop(unlock);
    holder.join().unwrap();
    assert!(
        retained,
        "the meter blocked recovery before the retirement slot"
    );
    pending.release.send(()).expect("release the old graph");
    let end = end.expect("recovery stored a failure but did not publish quarantine");
    lifecycle_authority::assert_end(&end, &pending.id, "quarantined", "engine");
    lifecycle_authority::assert_view(&end, "stopping", Some(&pending.id), false);
}

pub(super) async fn change_config_timeout(quarantine: bool) -> PendingStop {
    let mut pending = PendingStop::hold(quarantine).await;
    let mut config_events = Peer::connect(&pending.server).await;
    subscribe(&mut config_events, json!({"topics":["config-change"]})).await;
    pending.engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 0,
        ..ChangeDeadlines::PRODUCTION
    });
    let change = pending
        .operator
        .call("change-config", json!({"resolution":"1280x720"}))
        .await;
    assert_eq!(change.get("error"), None, "{change}");
    let result = &change["result"];
    let attempt = result["attempt_id"].as_str().expect("config attempt ID");
    assert_eq!(result["phase"], "rollback_failed", "{change}");
    assert_eq!(result["state"], "idle", "{change}");
    assert_eq!(result["reason"], "teardown_timeout", "{change}");
    for phase in ["applying", "rollback_failed"] {
        let event = config_events.next().await;
        let params = &event["params"];
        assert_eq!(params["type"], "config-change", "{event}");
        assert_eq!(params["attempt_id"], attempt, "{event}");
        assert_eq!(params["phase"], phase, "{event}");
        if phase == "rollback_failed" {
            assert_eq!(params["reason"], "teardown_timeout", "{event}");
        }
    }
    let before_stop = statuses(&pending.engine, &mut pending.observer).await;
    assert_eq!(before_stop.len(), 1, "{before_stop:?}");
    assert_status(&before_stop[0], "idle", None, false);
    assert_eq!(before_stop[0].get("stop_settlement"), None);
    assert_start_fenced(&mut pending.operator).await;
    pending
}

#[tokio::test]
async fn ordinary_stop_adopts_held_config_timeout_and_reports_release() {
    let mut pending = change_config_timeout(false).await;
    pending.expect_pending(0).await;
    assert_release(pending).await;
}

#[tokio::test]
async fn ordinary_stop_adopts_held_config_timeout_without_waiting_and_reports_quarantine() {
    let mut pending = change_config_timeout(true).await;
    // Adoption, not just retry, must not wait over the already-retiring owner.
    pending.expect_pending(30_000).await;
    assert_quarantine(pending).await;
}

#[tokio::test]
async fn ordinary_stop_adopts_held_internal_transition_timeout() {
    let mut pending = PendingStop::hold(false).await;
    pending.engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 0,
        ..ChangeDeadlines::PRODUCTION
    });
    Engine::request_internal_transition(
        &mut pending.engine.inner.lock(),
        TransitionKind::Suspend,
        race_start_params(),
    );
    assert!(pending
        .engine
        .internal_transition_tick(&tokio::runtime::Handle::current()));
    let transition = pending.observer.next().await;
    assert_status(&transition["params"], "streaming", Some(&pending.id), false);
    assert_eq!(
        transition["params"]["active_encode"]["capture"]["transition"]["kind"], "suspend",
        "{transition}"
    );
    let idle = pending.observer.next().await;
    assert_status(&idle["params"], "idle", None, false);
    assert_eq!(idle["params"].get("stop_settlement"), None);
    let error = pending.observer.next().await;
    let params = &error["params"];
    assert_eq!(params["type"], "error", "{error}");
    assert_eq!(params["code"], "capture_video_error", "{error}");
    assert_eq!(params["source"], "engine", "{error}");
    // The internal notice embeds the timeout cause in descriptive text.
    assert!(
        params["reason"].as_str().is_some_and(|reason| reason
            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .any(|token| token == "teardown_timeout")),
        "{error}"
    );
    assert_start_fenced(&mut pending.operator).await;

    pending.expect_pending(0).await;
    pending.release.send(()).unwrap();
    let released = terminal_edge(&pending.engine, &mut pending.observer).await;
    assert_status(&released, "idle", None, false);
    assert_eq!(
        released["stop_settlement"],
        json!({"attempt_id":pending.id,"outcome":"released"})
    );
    assert_eq!(pending.probe.stopped.load(Ordering::SeqCst), 1);
}
