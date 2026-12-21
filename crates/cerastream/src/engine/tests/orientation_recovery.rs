use super::*;
use crate::engine::capture::capture_leg_spec;

async fn portrait(fixture: &Fixture) -> Backup {
    Backup::with_orientation(
        fixture,
        true,
        false,
        true,
        Arc::new(StubTransport),
        |id, w, h, fps| {
            if id == "front" {
                device(id, h, w, fps)
            } else {
                device(id, w, h, fps)
            }
        },
        Some("portrait"),
    )
    .await
}

fn check_camera(pair: &Backup, camera: &DiscoveredDevice, expected: &str) {
    let owned = {
        let inner = pair.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(session.legs.iter().any(|leg| leg.id == camera.id));
        session.rebind.as_ref().unwrap().builds[&camera.id].clone()
    };
    let build = owned.leg_build();
    let (overrides, _) = build.per_device(camera);
    let spec = capture_leg_spec(
        &crate::engine::capture::CaptureLegBuild {
            overrides: &overrides,
            ..build
        },
        camera,
    )
    .unwrap();
    let src = spec.role_index(Role::VideoSource).unwrap();
    let filter = spec.links.iter().find(|l| l.from == src).unwrap().to;
    assert_eq!(spec.elements[filter].prop_value("caps"), Some(expected));
}

const FRONT: &str = "image/jpeg,width=1080,height=1920,framerate=30/1";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orientation_stays_on_original_camera_after_pick_apply_and_rejoin() {
    for manual in [true, false] {
        let fixture = Fixture::new();
        let pair = portrait(&fixture).await;
        let engine = &pair.engine;
        check_camera(&pair, &pair.front, FRONT);
        if manual {
            engine
                .switch_input(SwitchInputParams {
                    input_id: "rear".into(),
                    mode: InputMode::Manual,
                })
                .await
                .unwrap();
        }
        let delta = if manual {
            json!({"framerate":30})
        } else {
            json!({"input_id":"rear"})
        };
        let result = engine
            .change_config(serde_json::from_value(delta).unwrap())
            .await
            .unwrap();
        assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
        assert_eq!(on_air(engine).unwrap().0, "rear");
        rebuild(engine).await;
        assert_eq!(on_air(engine).unwrap().0, "rear");
        *engine.device_registry_guard() = registry_with_devices(vec![pair.rear.clone()]);
        engine.capture_rebind_tick();
        pair.rejoin();
        check_camera(&pair, &pair.front, FRONT);
        assert_eq!(on_air(engine).unwrap().1, "1080x1920");
        engine.stop(None).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orientation_survives_backup_adapt_restore_and_rollback() {
    let fixture = Fixture::new();
    let pair = portrait(&fixture).await;
    let engine = &pair.engine;
    let since = pair.lose_front();
    engine.rate_adapt_tick_at(since + Duration::from_secs(5));
    run_pending(engine).await;
    pair.check("rear", "720x1280", 30);
    check_camera(
        &pair,
        &pair.rear,
        "image/jpeg,width=1280,height=720,framerate=30/1",
    );
    pair.rejoin();
    check_camera(&pair, &pair.front, FRONT);
    pair.run_restore().await;
    pair.check("front", "1080x1920", 30);
    refuse_primary_build(&pair);
    let result = engine
        .change_config(serde_json::from_value(json!({"framerate":30})).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    check_camera(&pair, &pair.front, FRONT);
    engine.stop(None).await.unwrap();
}

/// An Apply whose oriented camera sends nothing is refused. When that camera still
/// sends nothing for the rollback, the rollback is never refused: the backup carries
/// the proven settings, and the camera keeps its orientation when it rejoins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orientation_rollback_with_a_silent_pick_stays_on_the_backup() {
    let fixture = Fixture::new();
    let pair = portrait(&fixture).await;
    let engine = &pair.engine;
    let silent = parking_lot::Mutex::new(2_u8);
    engine.set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
        if id == "front" {
            let mut left = silent.lock();
            if *left > 0 {
                *left -= 1;
                return Ok(None);
            }
        }
        playable(pipeline, switch, id, index)
    }));
    let result = engine
        .change_config(serde_json::from_value(json!({"framerate":30})).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    assert_eq!(result.state, StreamState::Streaming);
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert_eq!(session.active, "rear");
        assert_eq!(session.degraded_inputs, ["front"]);
        let pick = inner.intent.intended.as_ref().unwrap().input_id.as_deref();
        assert_eq!(pick, Some("front"));
    }
    pair.rejoin();
    check_camera(&pair, &pair.front, FRONT);
    engine.stop(None).await.unwrap();
}
