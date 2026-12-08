use super::*;
use cerastream_ipc::events::FailoverRatePolicy;
use cerastream_ipc::messages::{
    BitrateControl, ReloadAudioConfig, ReloadBitrate, ReloadConfigParams, ReloadSrt,
    SetBitrateParams,
};
use tokio::sync::oneshot;

const START_MAX: u32 = 8_000;
const LIVE_MAX: u32 = 4_000;

async fn started(revert: bool) -> Arc<Engine> {
    let (engine, _) = start_with_candidate(SessionPlan {
        connect_fails: revert,
        ..SessionPlan::healthy()
    })
    .await;
    engine
}

async fn start_with_candidate(candidate: SessionPlan) -> (Arc<Engine>, EventRx) {
    gstreamer::init().expect("GStreamer is required");
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let bus = EventBus::new();
    let events = bus.subscribe();
    engine.set_bus(bus);
    engine.set_change_deadlines(ChangeDeadlines {
        gate_ms: 5_000,
        ..fast_deadlines()
    });
    let (factory, _) = planned_factory(vec![
        SessionPlan::healthy(),
        candidate,
        SessionPlan::healthy(),
    ]);
    engine.set_test_session_factory(factory);
    let mut start = start_params();
    start.bitrate.max_bitrate = START_MAX;
    start.failover_rate_policy = Some(FailoverRatePolicy::Retime);
    engine.start(start).await.expect("Start at 8 Mbps");
    engine.inner.lock().session.as_ref().unwrap().bounds.set(
        crate::engine::bitrate_bounds::BitrateBounds::new(500, START_MAX),
    );
    engine.known_good_tick();
    (engine, events)
}

async fn rebuild(engine: &Engine, revert: bool) -> StartParams {
    let result = engine.change_config(delta_720p()).await.expect("Apply Now");
    assert_eq!(
        result.phase,
        if revert {
            ConfigChangePhase::Reverted
        } else {
            ConfigChangePhase::Applied
        },
        "{result:?}",
    );
    let installed = engine.inner.lock().current_params.clone().expect("session");
    assert_eq!(
        installed.resolution.as_deref(),
        (!revert).then_some("1280x720"),
    );
    installed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_bitrate_survives_resolution_rebuild() {
    let engine = started(false).await;
    let result = engine
        .set_bitrate(SetBitrateParams {
            max_bitrate: LIVE_MAX,
        })
        .await
        .expect("live encoder write");
    assert_eq!(result.bitrate_control, Some(BitrateControl::Encoder));
    assert_eq!(rebuild(&engine, false).await.bitrate.max_bitrate, LIVE_MAX);
    engine.stop(None).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_bitrate_survives_resolution_rollback() {
    let engine = started(true).await;
    engine
        .set_bitrate(SetBitrateParams {
            max_bitrate: LIVE_MAX,
        })
        .await
        .expect("live encoder write");
    assert_eq!(rebuild(&engine, true).await.bitrate.max_bitrate, LIVE_MAX);
    engine.stop(None).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_bounds_survive_apply_and_rollback() {
    for revert in [false, true] {
        let engine = started(revert).await;
        engine
            .reload_config(ReloadConfigParams {
                bitrate: Some(ReloadBitrate {
                    min_bitrate: Some(1_500),
                    max_bitrate: Some(5_000),
                    balancer: Some(BalancerAlgorithm::Fixed),
                }),
                ..Default::default()
            })
            .await
            .expect("live bounds");
        let bitrate = rebuild(&engine, revert).await.bitrate;
        assert_eq!(
            (bitrate.min_bitrate, bitrate.max_bitrate),
            (1_500, 5_000),
            "revert={revert}"
        );
        assert_eq!(bitrate.balancer, BalancerAlgorithm::Adaptive);
        engine.stop(None).await.expect("stop");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_policy_survives_rollback() {
    let engine = started(true).await;
    engine
        .reload_config(ReloadConfigParams {
            failover_rate_policy: Some(FailoverRatePolicy::Adapt),
            ..Default::default()
        })
        .await
        .expect("live policy");
    let installed = rebuild(&engine, true).await;
    assert_eq!(
        installed.failover_rate_policy,
        Some(FailoverRatePolicy::Adapt)
    );
    assert_eq!(
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .failover_rate_policy,
        FailoverRatePolicy::Adapt
    );
    engine.stop(None).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_audio_delay_survives_rollback() {
    let engine = started(true).await;
    engine
        .reload_config(ReloadConfigParams {
            audio: Some(ReloadAudioConfig {
                delay_ms: Some(321),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .expect("live audio delay");
    assert_eq!(
        rebuild(&engine, true).await.audio.and_then(|a| a.delay_ms),
        Some(321)
    );
    engine.stop(None).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_standby_reload_rebuilds_with_the_saved_pair_not_the_clamped_floor() {
    let engine = started(false).await;
    {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.active = crate::engine::STANDBY_LEG_ID.to_string();
        session.enter_standby_bitrate_floor();
    }
    engine
        .reload_config(ReloadConfigParams {
            bitrate: Some(ReloadBitrate {
                max_bitrate: Some(LIVE_MAX),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .expect("standby saves the ceiling");
    let bitrate = rebuild(&engine, false).await.bitrate;
    assert_eq!((bitrate.min_bitrate, bitrate.max_bitrate), (500, LIVE_MAX));
    engine.stop(None).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bitrate_write_after_apply_claim_is_not_lost_at_retirement() {
    use crate::engine::config_change::CLAIM_HELD;

    let engine = started(false).await;
    let (entered, claimed) = oneshot::channel();
    let (resume, held) = oneshot::channel();
    CLAIM_HELD
        .lock()
        .push((Arc::as_ptr(&engine) as usize, (entered, held)));
    let apply = {
        let engine = Arc::clone(&engine);
        tokio::spawn(async move { rebuild(&engine, false).await })
    };
    tokio::time::timeout(Duration::from_secs(2), claimed)
        .await
        .expect("Apply reaches its claim")
        .expect("claim barrier entered");
    engine
        .set_bitrate(SetBitrateParams {
            max_bitrate: LIVE_MAX,
        })
        .await
        .expect("the outgoing encoder is still live");
    resume.send(()).expect("Apply is waiting");
    assert_eq!(
        apply.await.expect("Apply task").bitrate.max_bitrate,
        LIVE_MAX
    );
    engine.stop(None).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reload_that_times_out_at_backend_admission_cannot_change_apply_or_restore() {
    use crate::engine::config_change::TestChangeIo;
    use crate::engine::reload::LEGACY_BACKEND_ADMISSION;

    let engine = started(false).await;
    let (entered, at_admission) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    LEGACY_BACKEND_ADMISSION
        .lock()
        .push((Arc::as_ptr(&engine) as usize, (entered, paused)));
    let reload = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move {
            engine
                .reload_config(
                    serde_json::from_value(serde_json::json!({
                        "bitrate": {"max_bitrate": LIVE_MAX},
                        "audio": {"backend": "alsa"}
                    }))
                    .unwrap(),
                )
                .await
        }
    });
    let bound = Duration::from_secs(4);
    tokio::time::timeout(bound, at_admission)
        .await
        .unwrap()
        .unwrap();

    let (at_gap, gap) = oneshot::channel();
    let (continue_apply, wait) = std::sync::mpsc::channel();
    let gap_gate = parking_lot::Mutex::new(Some((at_gap, wait)));
    let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
    *engine.test_change_io.lock() = Some(Arc::new(TestChangeIo::starting(Box::new({
        let seen = Arc::clone(&seen);
        move |engine, params| {
            seen.lock().push(params.bitrate.max_bitrate);
            let pause = gap_gate.lock().take();
            if let Some((at_gap, wait)) = pause {
                assert!(engine.inner.lock().session.is_none());
                at_gap.send(()).unwrap();
                tokio::task::block_in_place(|| wait.recv_timeout(bound)).unwrap();
                Err("candidate intentionally refused".into())
            } else {
                Ok(())
            }
        }
    }))));
    let apply = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move { engine.change_config(delta_720p()).await.unwrap() }
    });
    tokio::time::timeout(bound, gap).await.unwrap().unwrap();
    resume.send(()).unwrap();
    let refused = tokio::time::timeout(bound, reload).await.unwrap().unwrap();
    continue_apply.send(()).unwrap();
    let result = apply.await.unwrap();
    assert!(
        matches!(refused, Err(EngineError::Internal(ref reason))
        if reason == "idle audio backend reload admission timed out"),
        "{refused:?}"
    );
    assert_eq!(result.phase, ConfigChangePhase::Reverted);
    assert_eq!(*seen.lock(), [START_MAX, START_MAX]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unscoped_reload_waiting_in_apply_cannot_change_the_replacement_stream() {
    use crate::engine::config_change::TestChangeIo;
    use std::future::{poll_fn, Future};
    use std::pin::Pin;
    use std::task::Poll;

    async fn enqueue<F: Future>(mut job: Pin<&mut F>) {
        poll_fn(|cx| {
            assert!(job.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }

    let engine = started(false).await;
    let original = engine.inner.lock().current_stream().unwrap().0;
    let (at_gap, gap) = oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let latch = parking_lot::Mutex::new(Some((at_gap, wait)));
    let bound = Duration::from_secs(8);
    *engine.test_change_io.lock() = Some(Arc::new(TestChangeIo::starting(Box::new(
        move |engine, _| {
            let parked = latch.lock().take();
            if let Some((at_gap, wait)) = parked {
                assert!(engine.inner.lock().session.is_none());
                at_gap.send(()).unwrap();
                tokio::task::block_in_place(|| wait.recv_timeout(bound)).unwrap();
            }
            Err("held candidate refused".into())
        },
    ))));
    let apply = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move { engine.change_config(delta_720p()).await.unwrap() }
    });
    tokio::time::timeout(bound, gap).await.unwrap().unwrap();

    let mut replacement = start_params();
    replacement.bitrate.max_bitrate = START_MAX;
    replacement.failover_rate_policy = Some(FailoverRatePolicy::Retime);
    let reload = serde_json::from_value(serde_json::json!({
        "bitrate": {"max_bitrate": LIVE_MAX},
        "audio": {"backend": "pipewire", "delay_ms": 200},
        "failover_rate_policy": "adapt"
    }))
    .unwrap();
    let stop = engine.stop(None);
    let start = engine.start(replacement);
    let reload = engine.reload_config(reload);
    tokio::pin!(stop, start, reload);
    // Queue Stop, Start and reload behind the same Apply, in that order.
    enqueue(stop.as_mut()).await;
    enqueue(start.as_mut()).await;
    enqueue(reload.as_mut()).await;
    release.send(()).unwrap();
    let (stopped, started, reloaded) =
        tokio::time::timeout(bound, async { tokio::join!(stop, start, reload) })
            .await
            .expect("the queued operations settled");
    stopped.expect("Stop ends the old stream");
    started.expect("the queued Start installs its own stream");
    let reply = reloaded.expect("the backend preference can still be saved");
    apply.await.unwrap();

    let (id, installed) = {
        let inner = engine.inner.lock();
        (
            inner.current_stream().unwrap().0,
            inner.current_params.clone().unwrap(),
        )
    };
    engine.stop(None).await.expect("cleanup");
    assert_ne!(id, original);
    assert_eq!(installed.bitrate.max_bitrate, START_MAX);
    assert_eq!(
        installed.failover_rate_policy,
        Some(FailoverRatePolicy::Retime)
    );
    assert_eq!(
        installed.audio.as_ref().and_then(|audio| audio.delay_ms),
        None
    );
    assert!(reply.applied.bitrate.is_none());
    assert!(reply.applied.failover_rate_policy.is_none());
    let audio = reply.applied.audio.unwrap();
    assert!(audio.backend.is_some());
    assert!(audio.delay_ms.is_none());
}

async fn apply_policy_while_proving(reassert: bool) {
    let (engine, mut events) = start_with_candidate(SessionPlan::frozen()).await;
    let apply = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move {
            engine
                .change_config(ChangeConfigParams {
                    failover_rate_policy: Some(FailoverRatePolicy::Adapt),
                    ..delta_720p()
                })
                .await
                .unwrap()
        }
    });
    tokio::time::timeout(Duration::from_secs(4), async {
        let mut applying = false;
        loop {
            match &events.recv().await.unwrap().params {
                Event::ConfigChange {
                    phase: ConfigChangePhase::Applying,
                    ..
                } => applying = true,
                Event::Status {
                    state: StreamState::Streaming,
                    ..
                } if applying => break,
                _ => {}
            }
        }
    })
    .await
    .expect("the candidate is live but has not proved itself");
    if reassert {
        let reply = engine
            .reload_config(ReloadConfigParams {
                failover_rate_policy: Some(FailoverRatePolicy::Retime),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            reply.applied.failover_rate_policy,
            Some(FailoverRatePolicy::Retime)
        );
    }
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(!session.gate_sample().satisfied());
        for n in 0..GATE_MIN_FRAMES {
            session.produced.fetch_add(1, Ordering::SeqCst);
            session.liveness.record(n);
        }
    }
    assert_eq!(apply.await.unwrap().phase, ConfigChangePhase::Applied);
    let expected = if reassert {
        FailoverRatePolicy::Retime
    } else {
        FailoverRatePolicy::Adapt
    };
    {
        let inner = engine.inner.lock();
        assert_eq!(
            inner.session.as_ref().unwrap().failover_rate_policy,
            expected
        );
        assert_eq!(
            inner.current_params.as_ref().unwrap().failover_rate_policy,
            Some(expected)
        );
    }
    engine.stop(None).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_value_failover_reassertion_wins_over_a_proving_apply() {
    apply_policy_while_proving(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_installs_its_requested_policy_without_a_newer_write() {
    apply_policy_while_proving(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unapplied_bitrate_requests_do_not_reach_apply_or_rollback() {
    for revert in [false, true] {
        let engine = started(revert).await;
        assert!(matches!(
            engine
                .set_bitrate(SetBitrateParams { max_bitrate: 499 })
                .await,
            Err(EngineError::BitrateOutOfRange { .. })
        ));
        assert!(matches!(
            engine
                .reload_config(ReloadConfigParams {
                    bitrate: Some(ReloadBitrate {
                        min_bitrate: Some(START_MAX + 1),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .await,
            Err(EngineError::ParamsInvalid(_))
        ));
        {
            let mut inner = engine.inner.lock();
            let session = inner.session.as_mut().unwrap();
            session.encoder = None;
            session.mode = crate::engine::SessionMode::Passthrough;
        }
        let echoed = engine
            .set_bitrate(SetBitrateParams {
                max_bitrate: LIVE_MAX,
            })
            .await
            .expect("typed source-fixed result");
        assert_eq!(echoed.applied.max_bitrate, LIVE_MAX);
        assert_eq!(echoed.bitrate_control, Some(BitrateControl::SourceFixed));
        let result = engine
            .reload_config(ReloadConfigParams {
                bitrate: Some(ReloadBitrate {
                    max_bitrate: Some(3_000),
                    balancer: Some(BalancerAlgorithm::Fixed),
                    ..Default::default()
                }),
                srt: Some(ReloadSrt {
                    latency_ms: Some(900),
                }),
                ..Default::default()
            })
            .await
            .expect("typed source-fixed reload");
        assert_eq!(result.bitrate_control, Some(BitrateControl::SourceFixed));
        let installed = rebuild(&engine, revert).await;
        assert_eq!(
            (installed.bitrate.min_bitrate, installed.bitrate.max_bitrate),
            (500, START_MAX)
        );
        assert_eq!(installed.bitrate.balancer, BalancerAlgorithm::Adaptive);
        assert_eq!(installed.srt.latency_ms, 200);
        engine.stop(None).await.expect("stop");
    }
}
