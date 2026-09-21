use super::*;
use std::time::Instant;

#[test]
fn unresolved_release_blocks_source_changes_and_hundreds_of_ticks() {
    // Given one timed-out idle release and changing operator intent.
    let (leg, fixtures) = wedged_director();
    leg.deactivate();
    let started = Instant::now();
    let mut refused = 0;
    // When redials, rollbacks and periodic polls interleave for 300 cycles.
    for cycle in 0..300 {
        let id = format!("other-source-{cycle}");
        refused += usize::from(
            leg.activate(Some(&id)) == PreviewActivation::Failed(PreviewSourceFailure::DeviceBusy),
        );
        leg.leave_session();
        leg.release_vanished_idle(&[]);
    }
    let elapsed = started.elapsed();
    let sockets = fixtures.lock().observe(300);
    fixtures.lock().release();
    drop(leg);
    fixtures.lock().await_finalization();
    // Then IDs cannot bypass the shared encoder fence and polls never spend 3s each.
    assert_eq!(refused, 300);
    assert_eq!(sockets, 1);
    assert!(
        elapsed < Duration::from_secs(1),
        "poll burst took {elapsed:?}"
    );
}

#[test]
fn periodic_tick_reaps_late_release_and_allows_a_fresh_preview() {
    // Given a quarantined pipeline whose target eventually recovers.
    let (leg, fixtures) = wedged_director();
    leg.deactivate();
    fixtures.lock().release();
    let retiring = leg.state.lock().retiring.clone().expect("retained owner");
    assert!(retiring.stop_bounded(FIXTURE_BOUND));
    drop(retiring);
    // When the existing periodic presence hook runs with no new consumer action.
    leg.release_vanished_idle(&[]);
    let reaped = leg.state.lock().retiring.is_none();
    let old_gone = fixtures.lock().pipelines[0].upgrade().is_none();
    let activation = leg.activate(Some("recovered-video"));
    fixtures.lock().release();
    drop(leg);
    fixtures.lock().await_finalization();
    // Then ownership is reclaimed and future demand can build normally.
    assert!(reaped && old_gone);
    assert_eq!(activation, PreviewActivation::Active);
    assert_eq!(fixtures.lock().pipelines.len(), 2);
}

#[test]
fn concurrent_vanish_and_activation_cannot_escape_the_release_fence() {
    // Given a vanish caller waiting outside the director mutex.
    let (leg, fixtures) = wedged_director();
    let leg = Arc::new(leg);
    let other = Arc::clone(&leg);
    let vanish = std::thread::spawn(move || other.release_vanished_idle(&[]));
    let deadline = Instant::now() + FIXTURE_BOUND;
    while leg.state.lock().retiring.is_none() && Instant::now() < deadline {
        std::thread::yield_now();
    }
    // When a WS activation races the outstanding bounded stop.
    let activation = leg.activate(Some("another-device"));
    let built = fixtures.lock().pipelines.len();
    fixtures.lock().release();
    let vanished = vanish.join().expect("vanish caller");
    drop(leg);
    fixtures.lock().await_finalization();
    // Then the fence was installed before releasing the director lock.
    assert!(vanished);
    assert_eq!(
        activation,
        PreviewActivation::Failed(PreviewSourceFailure::DeviceBusy)
    );
    assert_eq!(built, 1);
}

#[test]
fn failed_builds_keep_their_pipeline_until_cleanup_is_acknowledged() {
    // Given a builder returning a failed but still resource-owning graph.
    gst::init().expect("GStreamer");
    let fixtures = Arc::new(Mutex::new(Wedges::default()));
    let build = Arc::clone(&fixtures);
    let leg = SharedPreviewLeg::new();
    leg.set_idle_builder(Box::new(move |_| {
        IdleBuildOutcome::CleanupRequired(
            build.lock().build(),
            PreviewSourceFailure::PipelineFailed,
        )
    }));
    // When repeated clients retry after the typed build failure.
    let first = leg.activate(Some("wedged-video"));
    let retries: Vec<_> = (0..300)
        .map(|_| leg.activate(Some("wedged-video")))
        .collect();
    let handoff = leg.enter_session();
    let built = fixtures.lock().pipelines.len();
    fixtures.lock().release();
    drop(leg);
    fixtures.lock().await_finalization();
    // Then failure remains typed, but never implies resource release.
    assert_eq!(
        first,
        PreviewActivation::Failed(PreviewSourceFailure::PipelineFailed)
    );
    assert!(retries
        .iter()
        .all(|r| *r == PreviewActivation::Failed(PreviewSourceFailure::DeviceBusy)));
    assert_eq!(handoff, Err(CaptureLeaseError::PreviewEncoderBusy));
    assert_eq!(built, 1);
}

#[tokio::test]
async fn engine_start_retries_fail_closed_before_any_session_build() {
    use cerastream_core::config::Config;
    use cerastream_hal::HardwareKind;
    use cerastream_ipc::engine::EngineControl;
    use cerastream_ipc::error::EngineError;
    use cerastream_ipc::messages::StartParams;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Given an actual engine with an idle preview stuck in its streaming task.
    let (leg, fixtures) = wedged_director();
    let mut engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.preview_leg = Arc::new(leg);
    let builds = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&builds);
    *engine.test_session_factory.lock() = Some(Arc::new(move || {
        observed.fetch_add(1, Ordering::SeqCst);
        Err(EngineError::Internal("session build must not run".into()))
    }));
    let params: StartParams = serde_json::from_value(serde_json::json!({
        "pipeline": "generic_test_pattern",
        "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000, "balancer": "adaptive"}
    }))
    .expect("wire start params");
    // When real start_locked rollback executes twice (not a simulated leave_session).
    let first = engine.start(params.clone()).await;
    let second = engine.start(params).await;
    fixtures.lock().release();
    drop(engine);
    fixtures.lock().await_finalization();
    // Then neither attempt may reach graph construction and both retain the typed refusal.
    for result in [first, second] {
        assert!(
            matches!(result, Err(EngineError::ParamsInvalid(message)) if message.starts_with("preview-encoder-busy"))
        );
    }
    assert_eq!(builds.load(Ordering::SeqCst), 0);
    assert_eq!(fixtures.lock().pipelines.len(), 1);
}
