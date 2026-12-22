use super::super::super::live_apply_camera_return::run_pending;
use super::*;

pub(super) static DUAL: AtomicBool = AtomicBool::new(false);
pub(super) static FAIL_NEXT: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);

pub(super) fn pad(engine: &Engine, id: &str) -> Option<(String, i32, i32, gst::Fraction)> {
    let inner = engine.inner.lock();
    let leg = inner
        .session
        .as_ref()?
        .legs
        .iter()
        .find(|l| l.id == id && l.is_capture)?;
    let caps = leg.elements.first()?.static_pad("src")?.current_caps()?;
    let row = caps.structure(0)?;
    Some((
        row.name().to_string(),
        row.get("width").ok()?,
        row.get("height").ok()?,
        row.get("framerate").ok()?,
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dual_mode_apply_keeps_each_negotiated_camera_tuple() {
    if !isolated() {
        return;
    }
    DUAL.store(true, Ordering::SeqCst);
    recordings();
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    let engine = Arc::new(engine);
    *engine.device_registry_guard() = registry_with_devices(vec![
        device("front", "serial-A", &BOTH),
        device("rear", "serial-B", &[(1280, 720), (1080, 1920)]),
    ]);
    for (direction, manual) in [
        ("portrait", true),
        ("landscape", false),
        ("portrait", false),
    ] {
        for (case, delta) in [
            ("shape", json!({"picture_shape":"widescreen"})),
            ("match", json!({"picture_shape":"match-feed"})),
            ("resolution", json!({"resolution":"1920x1080"})),
            ("larger-output", json!({"resolution":"2560x1440"})),
            ("rate", json!({"framerate":30})),
            ("faster-output", json!({"framerate":50})),
            ("codec", json!({"codec":"h264"})),
            ("codec-refusal", json!({"codec":"h265"})),
            ("bitrate", json!({})),
            ("composition", json!({"composition":null})),
            (
                "layout-refusal",
                json!({"composition":{"secondary_input_id":if manual {"front"}else{"rear"},"layout":"pip-bottom-right"}}),
            ),
            ("passthrough", json!({})),
            (
                "switch",
                json!({"input_id":if manual {"front"} else {"rear"}}),
            ),
            ("rollback", json!({"picture_shape":"widescreen"})),
        ].into_iter().chain(manual.then(|| ("smaller-output", json!({"resolution":"1280x720"})))) {
            eprintln!("dual-mode: {direction} manual={manual} {case}");
            launch(&engine, direction).await;
            if manual {
                switch(&engine, "rear").await;
            }
            let current = if manual { "rear" } else { "front" };
            let target = delta
                .get("input_id")
                .and_then(|v| v.as_str())
                .unwrap_or(current);
            let size = if target == "rear" {
                (1280, 720)
            } else if direction == "portrait" {
                (1080, 1920)
            } else {
                (1920, 1080)
            };
            let expected = (
                "image/jpeg".to_owned(),
                size.0,
                size.1,
                gst::Fraction::new(30, 1),
            );
            let before = pad(&engine, target).unwrap();
            assert_eq!(before, expected, "initial {target}");
            match case {
                "codec-refusal" | "layout-refusal" | "larger-output" => {
                    let graph = || {
                        engine
                            .inner
                            .lock()
                            .session
                            .as_ref()
                            .unwrap()
                            .pipeline
                            .clone()
                    };
                    let old = graph();
                    let error = engine
                        .change_config(serde_json::from_value(delta.clone()).unwrap())
                        .await
                        .unwrap_err();
                    assert_eq!(
                        error.rpc_code(),
                        cerastream_ipc::error::RpcErrorCode::ParamsInvalid
                    );
                    assert_eq!(graph(), old);
                }
                "bitrate" => {
                    let result = engine
                        .set_bitrate(SetBitrateParams { max_bitrate: 2500 })
                        .await
                        .unwrap();
                    assert_eq!(result.applied.max_bitrate, 2500);
                }
                "passthrough" => {
                    // Passthrough is a Start setting, not a change-config field.
                    for value in [VideoPassthrough::On, VideoPassthrough::Off] {
                        {
                            let mut inner = engine.inner.lock();
                            let mut params = inner
                                .intent
                                .merge_base(inner.current_params.as_ref().unwrap());
                            params.video_passthrough = Some(value);
                            Engine::request_internal_transition(
                                &mut inner,
                                cerastream_ipc::events::TransitionKind::Adapt,
                                params,
                            );
                        }
                        run_pending(&engine).await;
                        assert_eq!(
                            engine
                                .inner
                                .lock()
                                .current_params
                                .as_ref()
                                .unwrap()
                                .video_passthrough,
                            Some(value)
                        );
                        assert_eq!(pad(&engine, target).unwrap(), before);
                    }
                }
                _ => {
                    if case == "rollback" {
                        *FAIL_NEXT.lock() = Some(target.into());
                    }
                    let result = engine
                        .change_config(serde_json::from_value(delta.clone()).unwrap())
                        .await
                        .unwrap();
                    let phase = if case == "rollback" {
                        ConfigChangePhase::Reverted
                    } else {
                        ConfigChangePhase::Applied
                    };
                    assert_eq!(result.phase, phase, "{result:?}");
                }
            }
            let actual = pad(&engine, target);
            let (active, output) = {
                let inner = engine.inner.lock();
                let session = inner.session.as_ref().unwrap();
                (session.active.clone(), session.encode_resolution.clone())
            };
            engine.stop(None).await.unwrap();
            assert_eq!(active, target);
            assert_eq!(
                actual.as_ref(),
                Some(&before),
                "{case} changed {target}, output={output}"
            );
            let wide = case == "shape" || case == "match" && size.0 > size.1;
            assert_eq!(
                output,
                if wide {
                    "1920x1080"
                } else if case == "smaller-output" {
                    "720x1280"
                } else {
                    "1080x1920"
                }
            );
        }
    }
}
