use super::*;

const RECOVERY: &str = "capture_transition_active";

fn hold_after_clear(engine: &Engine) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (published, observed) = oneshot::channel();
    let (resume, held) = mpsc::channel();
    *engine.recovery_clear_barrier.lock() = Some((published, held));
    (observed, resume)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_recovery_clear_means_lifecycle_is_already_unlocked() {
    let (engine, server, build) = gated_setup(2, &[]);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    let (published, resume) = hold_after_clear(&engine);

    request_transition(&engine, TransitionKind::Suspend);
    entered(&build).await;
    let active = until(&mut observer, |frame| frame[RECOVERY] == true).await;
    build.release.send(()).unwrap();
    timeout(Duration::from_secs(5), published)
        .await
        .unwrap()
        .unwrap();
    let cleared = until(&mut observer, |frame| frame[RECOVERY] == false).await;
    assert_view(&cleared, "streaming", Some(&id), false);
    assert!(
        cleared["seq"].as_u64() > active["seq"].as_u64(),
        "{cleared}"
    );
    assert!(
        engine.lifecycle.try_lock().is_ok(),
        "the clear was delivered while recovery still owned lifecycle: {cleared}"
    );
    resume.send(()).unwrap();
    operator.call("stop", Value::Null).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_idle_keeps_the_retained_owner_active_until_recovery_unlocks() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (release, held) = oneshot::channel::<()>();
    engine.inner.lock().session.as_mut().unwrap().audio_thread =
        Some(std::thread::spawn(move || {
            let _ = held.blocking_recv();
        }));
    engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 0,
        ..ChangeDeadlines::PRODUCTION
    });
    let (mut observer, _) = observe(&server).await;
    let (published, resume) = hold_after_clear(&engine);

    request_transition(&engine, TransitionKind::Suspend);
    let idle = until(&mut observer, |frame| frame["state"] == "idle").await;
    assert_view(&idle, "idle", Some(&id), false);
    assert_eq!(
        idle[RECOVERY], true,
        "Idle must not clear a retained owner: {idle}"
    );
    timeout(Duration::from_secs(5), published)
        .await
        .unwrap()
        .unwrap();
    let cleared = until(&mut observer, |frame| frame[RECOVERY] == false).await;
    assert_view(&cleared, "idle", Some(&id), false);
    assert!(cleared["seq"].as_u64() > idle["seq"].as_u64(), "{cleared}");
    assert!(engine.lifecycle.try_lock().is_ok(), "{cleared}");
    resume.send(()).unwrap();
    release.send(()).unwrap();
    until_reaping(&engine, &mut observer, |frame| frame["vacant"] == true).await;
}

/// A recovery that unwinds right after its claim, inside the section that
/// claimed it, leaves no claim behind: its guard already existed, so the claim
/// clears and the next recovery is admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recovery_unwound_right_after_its_claim_leaves_no_claim_behind() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    crate::engine::config_change::CHANGE_PANIC
        .lock()
        .push((Arc::as_ptr(&engine) as usize, "internal-claimed"));

    request_transition(&engine, TransitionKind::Suspend);
    let active = until(&mut observer, |frame| frame[RECOVERY] == true).await;
    // Shorter than a peer read's own budget, so a held claim fails here.
    let cleared = timeout(
        Duration::from_secs(4),
        until(&mut observer, |frame| frame[RECOVERY] == false),
    )
    .await
    .expect("a recovery that unwound after its claim left it held");
    assert_eq!(cleared["stream_id"], id, "{cleared}");
    assert!(
        cleared["seq"].as_u64() > active["seq"].as_u64(),
        "{cleared}"
    );
    request_transition(&engine, TransitionKind::Suspend);
    until(&mut observer, |frame| frame[RECOVERY] == true).await;
    operator.call("stop", Value::Null).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unwinding_recovery_unlocks_before_clearing_its_live_identity() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    let (published, resume) = hold_after_clear(&engine);
    engine.set_test_session_factory(Arc::new(|| panic!("recovery build unwind")));

    request_transition(&engine, TransitionKind::Suspend);
    let active = until(&mut observer, |frame| frame[RECOVERY] == true).await;
    timeout(Duration::from_secs(5), published)
        .await
        .unwrap()
        .unwrap();
    let cleared = until(&mut observer, |frame| frame[RECOVERY] == false).await;
    assert_eq!(cleared["stream_id"], id, "{cleared}");
    assert!(
        cleared["seq"].as_u64() > active["seq"].as_u64(),
        "{cleared}"
    );
    assert!(engine.lifecycle.try_lock().is_ok(), "{cleared}");
    resume.send(()).unwrap();
    operator.call("stop", Value::Null).await;
}
