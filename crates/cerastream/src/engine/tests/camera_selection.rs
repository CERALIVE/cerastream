//! Exercise the live graph, including the interval between a transaction's
//! claim and the admission of its teardown.
use super::*;
use crate::engine::{config_change::CLAIM_HELD, held_devices::leg_input_kind};
use cerastream_core::sources::SourceSpec;

async fn pick(engine: &Engine, id: &str) {
    let reply = engine
        .switch_input(SwitchInputParams {
            input_id: id.into(),
            mode: InputMode::Manual,
        })
        .await
        .unwrap();
    assert_eq!(reply.active_input, id);
    assert_eq!(on_air(engine).unwrap().0, id);
}

async fn apply(engine: &Engine, delta: serde_json::Value) -> ChangeConfigResult {
    engine
        .change_config(serde_json::from_value(delta).unwrap())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_pick_is_the_rollback_camera() {
    for stage in [RestoreQueued, Primary] {
        for vertical in [false, true] {
            let fixture = Fixture::new();
            let transport = Arc::new(RejectOnce::default());
            let pair = arrange(&fixture, stage, vertical, transport.clone()).await;
            let engine = &pair.engine;
            let selected = if stage == RestoreQueued {
                &pair.front
            } else {
                &pair.rear
            };
            pick(engine, &selected.id).await;
            *engine.device_registry_guard() = registry_with_devices(vec![selected.clone()]);
            engine.capture_rebind_tick();
            let before = on_air(engine).unwrap();
            assert_eq!(before.0, selected.id);
            let source_mode = || {
                let inner = engine.inner.lock();
                let session = inner.session.as_ref()?;
                let build = session.rebind.as_ref()?.builds[&selected.id].leg_build();
                build.per_device(selected).1
            };
            let working = source_mode().unwrap();
            transport.0.store(true, Ordering::SeqCst);
            let result = apply(engine, json!({"framerate":25})).await;
            let live = on_air(engine);
            let restored = source_mode();
            if live.is_some() {
                engine.stop(None).await.unwrap();
            }
            assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
            assert_eq!(result.state, StreamState::Streaming);
            assert_eq!(live, Some(before));
            assert_eq!(restored, Some(working), "{stage:?}");
        }
    }
}

async fn unconfirmed_camera_start(
    fixture: &Fixture,
    shape: Option<&str>,
    lock: Option<&str>,
    transport: Arc<RejectOnce>,
) -> Backup {
    gst::init().unwrap();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, transport);
    let camera = |id: &str, w, h| {
        DiscoveredDevice::video(id, id).with_caps_entries(
            ["30/1", "25/1"]
                .into_iter()
                .map(|fps| CapsEntry::new("image/jpeg").dims(w, h).framerate(fps))
                .collect(),
        )
    };
    let front = camera("front", 1920, 1080);
    let rear = camera("rear", 1280, 720);
    *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), rear.clone()]);
    engine.set_test_leg_realizer(Arc::new(playable));
    let params = serde_json::from_value(json!({
        "pipeline":"v4l_mjpeg","input_id":"front","resolution":"1920x1080",
        "picture_shape":shape,"locked_size":lock,"failover_rate_policy":"adapt",
        "framerate":30,"video_passthrough":"off","audio":{"mode":"none"},
        "srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
        "bitrate":{"min_bitrate":500,"max_bitrate":3000,"balancer":"fixed"}
    }))
    .unwrap();
    let engine = Arc::new(engine);
    engine.start(params).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .gate_sample()
            .satisfied()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(engine.known_good_confirmed().is_none());
    Backup {
        engine,
        front,
        rear,
        refuse: Arc::default(),
    }
}

async fn keep_adapted_camera(shape: Option<&str>, lock: Option<&str>, pixels: &str) {
    use crate::engine::capture::{capture_leg_spec, source_mode::SourceModeClass, CaptureLegBuild};
    let fixture = Fixture::new();
    let pair = unconfirmed_camera_start(&fixture, shape, lock, Arc::default()).await;
    let engine = &pair.engine;
    engine.known_good_tick();
    let since = pair.lose_front();
    engine.rate_adapt_tick_at(since + Duration::from_secs(5));
    run_pending(engine).await;
    pair.rejoin();
    pair.queue_restore();
    assert_eq!(queue(engine).unwrap().0, TransitionKind::Restore);
    pick(engine, "rear").await;
    assert!(queue(engine).is_none());
    let result = apply(engine, json!({"framerate":25})).await;
    assert_eq!(result.phase, ConfigChangePhase::Applied);
    let live = on_air(engine).unwrap();
    let (caps, mode, intended) = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let build = session.rebind.as_ref().unwrap().builds["rear"].leg_build();
        let (overrides, mode) = build.per_device(&pair.rear);
        let spec = capture_leg_spec(
            &CaptureLegBuild {
                overrides: &overrides,
                ..build
            },
            &pair.rear,
        )
        .unwrap();
        let caps = spec
            .elements
            .iter()
            .flat_map(|el| &el.props)
            .map(|(_, v)| v)
            .find(|v| v.starts_with("image/jpeg"))
            .unwrap()
            .clone();
        (
            caps,
            mode.unwrap(),
            inner.intent.intended.as_ref().unwrap().resolution.clone(),
        )
    };
    engine.stop(None).await.unwrap();
    assert_eq!(live.0, "rear");
    assert_eq!(live.1, pixels);
    assert_eq!(caps, "image/jpeg,width=1280,height=720,framerate=25/1");
    assert_eq!(mode.class, SourceModeClass::Native);
    assert_eq!(intended.as_deref(), Some("1280x720"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kept_backup_omitted_shape() {
    keep_adapted_camera(None, None, "1280x720").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kept_backup_widescreen() {
    keep_adapted_camera(Some("widescreen"), None, "1280x720").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kept_backup_vertical() {
    keep_adapted_camera(Some("vertical"), None, "720x1280").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kept_backup_explicit_lock() {
    keep_adapted_camera(Some("match-feed"), Some("1440x1080"), "960x720").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn camera_apply_before_first_tick_rechecks_live_proof() {
    let fixture = Fixture::new();
    let transport = Arc::new(RejectOnce::default());
    let pair = unconfirmed_camera_start(&fixture, None, None, transport.clone()).await;
    let engine = &pair.engine;
    let before = on_air(engine).unwrap();
    transport.0.store(true, Ordering::SeqCst);
    let result = apply(engine, json!({"framerate":25})).await;
    let after = on_air(engine);
    if after.is_some() {
        engine.stop(None).await.unwrap();
    }
    assert!(!transport.0.load(Ordering::SeqCst));
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    assert_eq!(result.state, StreamState::Streaming);
    assert_eq!(after, Some(before));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_apply_after_early_loss_and_return_restores_front_camera() {
    let fixture = Fixture::new();
    let transport = Arc::new(RejectOnce::default());
    let pair = unconfirmed_camera_start(&fixture, None, None, transport.clone()).await;
    let engine = &pair.engine;
    let since = pair.lose_front();
    engine.rate_adapt_tick_at(since + Duration::from_secs(5));
    run_pending(engine).await;
    assert_eq!(on_air(engine).unwrap().0, "rear");
    pair.rejoin();
    pair.run_restore().await;
    let before = on_air(engine).unwrap();
    assert_eq!(before.0, "front");
    assert_eq!(before.1, "1920x1080");
    engine.known_good_tick();
    assert!(engine.known_good_confirmed().is_none());

    transport.0.store(true, Ordering::SeqCst);
    let result = apply(engine, json!({"framerate":25})).await;
    assert!(!transport.0.load(Ordering::SeqCst));
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    assert_eq!(result.state, StreamState::Streaming);
    assert_eq!(on_air(engine), Some(before));
    engine.stop(None).await.unwrap();
}

async fn competing_pick(adapt: bool) {
    for vertical in [false, true] {
        let fixture = Fixture::new();
        let pair = arrange(&fixture, AdaptQueued, vertical, Arc::default()).await;
        pair.rejoin();
        let engine = &pair.engine;
        assert_eq!(on_air(engine).unwrap().0, "rear");
        assert_eq!(queue(engine).unwrap().0, TransitionKind::Adapt);
        let wait = Duration::from_secs(10);
        if adapt {
            let held = engine.lifecycle.lock().await;
            let other = Arc::clone(engine);
            let job = tokio::spawn(async move { run_pending(&other).await });
            tokio::time::timeout(wait, async {
                while !engine.inner.lock().change_in_flight {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            pick(engine, "front").await;
            drop(held);
            job.await.unwrap();
        } else {
            let (claimed, reached) = tokio::sync::oneshot::channel();
            let (resume, held) = tokio::sync::oneshot::channel();
            CLAIM_HELD
                .lock()
                .push((Arc::as_ptr(engine) as usize, (claimed, held)));
            let other = Arc::clone(engine);
            let job = tokio::spawn(async move { apply(&other, json!({"framerate":25})).await });
            tokio::time::timeout(wait, reached).await.unwrap().unwrap();
            pick(engine, "front").await;
            resume.send(()).unwrap();
            assert_eq!(job.await.unwrap().phase, ConfigChangePhase::Applied);
        }
        engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(8));
        let active = engine.list_switch_targets().await.unwrap().active_input;
        let fps = engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .encode_framerate;
        let pending = queue(engine);
        engine.stop(None).await.unwrap();
        assert_eq!(active.as_deref(), Some("front"));
        assert_eq!(fps, if adapt { 30.0 } else { 25.0 });
        assert!(pending.is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_pick_supersedes_taken_adapt() {
    competing_pick(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_pick_survives_claimed_apply() {
    competing_pick(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listed_camera_can_be_applied_before_it_has_a_leg() {
    for stage in [Primary, Degraded] {
        for vertical in [false, true] {
            let fixture = Fixture::new();
            let pair = arrange(&fixture, stage, vertical, Arc::default()).await;
            let engine = &pair.engine;
            let mut cameras = vec![pair.rear.clone(), device("right", 1920, 1080, "30/1")];
            if stage == Primary {
                cameras.insert(0, pair.front.clone());
            }
            *engine.device_registry_guard() = registry_with_devices(cameras);
            engine.capture_rebind_tick();
            assert!(engine
                .list_devices(None)
                .await
                .unwrap()
                .devices
                .iter()
                .any(|row| row.input_id == "right"));
            assert!(!on_air(engine).unwrap().2.iter().any(|id| id == "right"));
            let result = apply(engine, json!({"input_id":"right"})).await;
            assert_eq!(result.phase, ConfigChangePhase::Applied);
            assert_eq!(on_air(engine).unwrap().0, "right");
            engine.stop(None).await.unwrap();
        }
    }
}

async fn defaults(fixture: &Fixture, selected: &str, vertical: bool) -> Backup {
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    let front = device("front", 1920, 1080, "30/1");
    let rear = device("rear", 1280, 720, "30/1");
    *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), rear.clone()]);
    engine.set_test_leg_realizer(Arc::new(playable));
    let params = serde_json::from_value(json!({
        "pipeline":"v4l_mjpeg","input_id":selected,"picture_shape":vertical.then_some("vertical"),
        "framerate":30,"video_passthrough":"off","audio":{"mode":"none"},
        "srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
        "bitrate":{"min_bitrate":500,"max_bitrate":3000,"balancer":"fixed"}
    }))
    .unwrap();
    let engine = Arc::new(engine);
    engine.start(params).await.unwrap();
    Backup {
        engine,
        front,
        rear,
        refuse: Arc::default(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_returns_selection_to_discovery_order() {
    gst::init().unwrap();
    for vertical in [false, true] {
        let fixture = Fixture::new();
        let pair = defaults(&fixture, "rear", vertical).await;
        let engine = &pair.engine;
        assert_eq!(on_air(engine).unwrap().0, "rear");
        let result = apply(engine, json!({"pipeline":"auto","input_id":null})).await;
        let live = on_air(engine).unwrap();
        let running = engine.inner.lock().current_params.clone().unwrap();
        engine.stop(None).await.unwrap();
        assert_eq!(result.phase, ConfigChangePhase::Applied);
        assert_eq!(live.0, "front");
        assert_eq!(live.1, if vertical { "720x1280" } else { "1920x1080" });
        assert!(running.input_id.is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picking_backup_never_turns_output_pixels_into_a_capture_mode() {
    gst::init().unwrap();
    for vertical in [false, true] {
        for lost in [false, true] {
            let fixture = Fixture::new();
            let pair = defaults(&fixture, "front", vertical).await;
            if lost {
                pair.lose_front();
            }
            let engine = &pair.engine;
            let result = apply(engine, json!({"input_id":"rear"})).await;
            assert_eq!(result.phase, ConfigChangePhase::Applied);
            let live = on_air(engine).unwrap();
            let (source, mode) = {
                let inner = engine.inner.lock();
                let session = inner.session.as_ref().unwrap();
                let build = session.rebind.as_ref().unwrap().builds["rear"].leg_build();
                let (overrides, mode) = build.per_device(&pair.rear);
                let kind = leg_input_kind(
                    &crate::engine::capture::CaptureLegBuild {
                        overrides: &overrides,
                        ..build
                    },
                    &pair.rear,
                )
                .unwrap();
                (SourceSpec::build(kind), mode)
            };
            engine.stop(None).await.unwrap();
            let caps = source
                .elements
                .iter()
                .flat_map(|el| &el.props)
                .map(|(_, v)| v)
                .find(|v| v.starts_with("image/jpeg"))
                .unwrap();
            assert_eq!(caps, "image/jpeg,framerate=30/1");
            assert_eq!(mode, None);
            assert_eq!(live.0, "rear");
            assert_eq!(live.1, if vertical { "1080x1920" } else { "1280x720" });
        }
    }
}
