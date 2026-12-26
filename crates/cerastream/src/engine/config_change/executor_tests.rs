//! The actual transaction with memory-only native I/O ports: no media or teardown.
use std::sync::Arc;
use std::time::{Duration, Instant};

use cerastream_core::config::Config;
use cerastream_core::graph::{Overrides, VideoCodec};
use cerastream_core::sources::{DeviceRegistry, DiscoveredDevice, InputKind, NullSink};
use cerastream_hal::HardwareKind;
use parking_lot::Mutex;

use super::*;
use crate::engine::capture::{
    capture_intent_from_pipeline, requested_capture_mode, resolve_input_kind_in_mode,
};

#[path = "executor_tests/match_feed.rs"]
mod match_feed;

#[derive(Debug, Clone, PartialEq)]
struct Opened {
    serial: Option<String>,
    node: String,
    params: StartParams,
}

fn camera(serial: &str, node: &str) -> DiscoveredDevice {
    let mut device = DiscoveredDevice::video(serial, node);
    device.hardware_serial = Some(serial.into());
    device.platform_hints.vendor_id = Some("0x2ca3".into());
    device.platform_hints.product_id = Some("0x0023".into());
    device.caps_summary.media_types = vec!["video/x-h264".into(), "image/jpeg".into()];
    device
}

fn current_params() -> StartParams {
    serde_json::from_value(serde_json::json!({
        "pipeline":"libuvch264", "input_id":"/dev/video1", "input_mode":"uvc_h264",
        "srt":{"host":"127.0.0.1","port":9000,"latency_ms":2000},
        "bitrate":{"min_bitrate":500,"max_bitrate":6000}
    }))
    .unwrap()
}

fn request() -> StartParams {
    let clear: ChangeConfigParams =
        serde_json::from_str(r#"{"pipeline":"usb_mjpeg","input_mode":null}"#).unwrap();
    merge_delta(&current_params(), &clear)
}

fn fixture(returned_node: &str, outcome: BarrierOutcome) -> (Engine, Arc<Mutex<Vec<Opened>>>) {
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    {
        let original = current_params();
        let mut inner = engine.inner.lock();
        inner.current_params = Some(original.clone());
        inner.intent.on_operator_start(original);
    }
    let opened = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&opened);
    let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
    let now = Instant::now();
    registry.observe_added(camera("camera-A", returned_node), now);
    if returned_node != "/dev/video1" {
        registry.observe_added(camera("camera-B", "/dev/video1"), now);
    }
    registry.flush(now);
    *engine.device_registry_guard() = registry;
    *engine.test_change_io.lock() = Some(Arc::new(TestChangeIo {
        retire: false,
        barrier: Some(UsbIdentity {
            vendor_id: Some("2ca3".into()),
            product_id: Some("0023".into()),
            serial: Some("camera-A".into()),
        }),
        outcome,
        start: Box::new(move |engine, params| {
            let registry = engine.device_registry_guard();
            let device = match params.input_id.as_deref() {
                Some(id) => registry.get(id),
                None => registry.list().first().copied(),
            }
            .ok_or_else(|| "requested capture destination is absent".to_string())?;
            let kind = resolve_input_kind_in_mode(
                capture_intent_from_pipeline(&params.pipeline)
                    .map_err(|error| error.to_string())?,
                device,
                &Overrides::default(),
                VideoCodec::H264,
                requested_capture_mode(params.input_mode).map_err(|error| error.to_string())?,
            )
            .map_err(|error| error.to_string())?;
            let node = match kind {
                InputKind::Mjpeg {
                    device: Some(node), ..
                } => node,
                other => return Err(format!("expected a resolved MJPEG open, got {other:?}")),
            };
            recorded.lock().push(Opened {
                serial: device.hardware_serial.clone(),
                node,
                params: params.clone(),
            });
            // The fake native start port honors start_locked's runtime commit.
            // KnownGood and operator acceptance remain the real executor's work.
            let mut inner = engine.inner.lock();
            inner.current_params = Some(params.clone());
            inner.state = StreamState::Streaming;
            Ok(())
        }),
    }));
    (engine, opened)
}

async fn assert_resolved_target(node: &str, explicit_selection: bool) {
    let (engine, opened) = fixture(node, BarrierOutcome::Resolved { node: node.into() });
    let intended = if explicit_selection {
        request()
    } else {
        let clear_id: ChangeConfigParams = serde_json::from_str(r#"{"input_id":null}"#).unwrap();
        merge_delta(&request(), &clear_id)
    };
    let mut expected_intent = intended.clone();
    let mut expected = intended.clone();
    expected.input_id = Some(node.into());
    if explicit_selection {
        expected_intent.input_id = Some(node.into());
    }

    let result = engine
        .run_change(
            "resolved-target",
            PreparedChange {
                intended: intended.clone(),
                projection: intended,
                claimed: None,
            },
            ChangeDeadlines::PRODUCTION,
        )
        .await;

    assert_eq!(result.phase, ConfigChangePhase::Applied);
    assert_eq!(
        *opened.lock(),
        vec![Opened {
            serial: Some("camera-A".into()),
            node: node.into(),
            params: expected.clone(),
        }]
    );
    assert_eq!(engine.known_good.lock().confirmed(), Some(expected.clone()));
    assert_eq!(engine.inner.lock().current_params, Some(expected));
    assert_eq!(engine.inner.lock().intent.intended, Some(expected_intent));
    assert_eq!(
        engine.inner.lock().intent.projection_diverged,
        !explicit_selection
    );
}

#[tokio::test]
async fn resolved_node_rebuilds_a_when_b_has_taken_the_old_node() {
    assert_resolved_target("/dev/video7", true).await;
}

#[tokio::test]
async fn unchanged_node_keeps_the_same_rebuild_destination() {
    assert_resolved_target("/dev/video1", true).await;
}

#[tokio::test]
async fn automatic_selection_binds_the_fresh_runtime_target_without_pinning_intent() {
    assert_resolved_target("/dev/video7", false).await;
}

/// A mode switch that renumbers the operator's pick keeps it the operator's pick: the
/// candidate built at the new node takes a silent camera as a live loss, while any
/// other camera is still a new pick there.
#[tokio::test]
async fn a_renumbered_pick_stays_the_operators_pick() {
    use crate::engine::capture_resilience::StartOrigin;
    let node = "/dev/video7";
    let (engine, _) = fixture(node, BarrierOutcome::Resolved { node: node.into() });
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    *engine.test_change_io.lock() = Some(Arc::new(TestChangeIo {
        retire: false,
        barrier: Some(UsbIdentity {
            vendor_id: Some("2ca3".into()),
            product_id: Some("0023".into()),
            serial: Some("camera-A".into()),
        }),
        outcome: BarrierOutcome::Resolved { node: node.into() },
        start: Box::new(move |engine, params| {
            let picked = params.input_id.as_deref();
            record.lock().push((
                picked.map(str::to_string),
                engine.camera_origin(StartOrigin::Operator, picked),
                engine.camera_origin(StartOrigin::Operator, Some("/dev/video9")),
            ));
            let mut inner = engine.inner.lock();
            inner.current_params = Some(params.clone());
            inner.state = StreamState::Streaming;
            Ok(())
        }),
    }));
    let intended = request();
    let change = PreparedChange {
        intended: intended.clone(),
        projection: intended,
        claimed: None,
    };
    let result = engine
        .run_change("renumbered-pick", change, ChangeDeadlines::PRODUCTION)
        .await;
    assert_eq!(result.phase, ConfigChangePhase::Applied);
    assert_eq!(
        *seen.lock(),
        [(
            Some(node.to_string()),
            StartOrigin::Internal,
            StartOrigin::Operator
        )]
    );
}

#[tokio::test]
async fn an_unavailable_fresh_target_never_falls_back_to_the_reused_node() {
    let (engine, opened) = fixture(
        "/dev/video7",
        BarrierOutcome::Resolved {
            node: "/dev/video7".into(),
        },
    );
    {
        let mut registry = engine.device_registry_guard();
        let now = Instant::now();
        registry.observe_removed("/dev/video7", now);
        registry.flush(now);
    }
    let intended = request();

    let result = engine
        .run_change(
            "missing-fresh-target",
            PreparedChange {
                intended: intended.clone(),
                projection: intended,
                claimed: None,
            },
            ChangeDeadlines::PRODUCTION,
        )
        .await;

    assert_eq!(result.phase, ConfigChangePhase::RollbackFailed);
    assert!(opened.lock().is_empty());
    assert_eq!(engine.known_good.lock().confirmed(), None);
    assert_eq!(engine.inner.lock().current_params, None);
    assert_eq!(engine.inner.lock().intent.intended, Some(current_params()));
}

#[tokio::test]
async fn barrier_failure_never_starts_or_accepts_the_candidate() {
    for outcome in [BarrierOutcome::Timeout, BarrierOutcome::IdentityChanged] {
        let reason = outcome.reason().unwrap();
        let (engine, opened) = fixture("/dev/video7", outcome);

        let intended = request();
        let result = engine
            .run_change(
                "barrier-failure",
                PreparedChange {
                    intended: intended.clone(),
                    projection: intended,
                    claimed: None,
                },
                ChangeDeadlines::PRODUCTION,
            )
            .await;

        assert_eq!(result.phase, ConfigChangePhase::RollbackFailed);
        assert!(result.reason.unwrap().starts_with(reason));
        assert!(opened.lock().is_empty());
        assert_eq!(engine.known_good.lock().confirmed(), None);
        assert_eq!(engine.inner.lock().current_params, None);
        assert_eq!(engine.inner.lock().intent.intended, Some(current_params()));
    }
}

fn confirm_at_old_node(engine: &Engine, serial: &str) {
    let mut before = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
    let now = Instant::now();
    before.observe_added(camera(serial, "/dev/video1"), now);
    before.flush(now);
    let after = std::mem::replace(&mut *engine.device_registry_guard(), before);
    engine.force_known_good(current_params());
    *engine.device_registry_guard() = after;
}

fn fail_candidate_gate(engine: &Engine, opened: &Arc<Mutex<Vec<Opened>>>) {
    let original = engine.test_change_io.lock().clone().unwrap();
    let recorded = Arc::clone(opened);
    *engine.test_change_io.lock() = Some(Arc::new(TestChangeIo {
        retire: false,
        barrier: original.barrier.clone(),
        outcome: original.outcome.clone(),
        start: Box::new(move |engine, params| {
            let (serial, node) = {
                let registry = engine.device_registry_guard();
                let id = params
                    .input_id
                    .as_deref()
                    .ok_or_else(|| "missing target".to_string())?;
                let device = registry
                    .get(id)
                    .ok_or_else(|| "missing device".to_string())?;
                resolve_input_kind_in_mode(
                    capture_intent_from_pipeline(&params.pipeline)
                        .map_err(|error| error.to_string())?,
                    device,
                    &Overrides::default(),
                    VideoCodec::H264,
                    requested_capture_mode(params.input_mode).map_err(|error| error.to_string())?,
                )
                .map_err(|error| error.to_string())?;
                (device.hardware_serial.clone(), device.path.clone().unwrap())
            };
            recorded.lock().push(Opened {
                serial,
                node,
                params: params.clone(),
            });
            {
                let mut inner = engine.inner.lock();
                inner.current_params = Some(params.clone());
                inner.state = StreamState::Streaming;
            }
            if params.pipeline == "usb_mjpeg" {
                Err("injected candidate outcome-gate failure".into())
            } else {
                Ok(())
            }
        }),
    }));
}

async fn assert_confirmed_rollback(serial: &str, expected_node: &str) {
    let (engine, opened) = fixture(
        "/dev/video7",
        BarrierOutcome::Resolved {
            node: "/dev/video7".into(),
        },
    );
    // Bind confirmation before A moves and B acquires its former path.
    confirm_at_old_node(&engine, serial);
    fail_candidate_gate(&engine, &opened);
    let intended = request();
    let mut candidate = intended.clone();
    candidate.input_id = Some("/dev/video7".into());
    let mut restored = current_params();
    restored.input_id = Some(expected_node.into());

    let result = engine
        .run_change(
            "confirmed-rollback",
            PreparedChange {
                intended: intended.clone(),
                projection: intended,
                claimed: None,
            },
            ChangeDeadlines::PRODUCTION,
        )
        .await;

    assert_eq!(result.phase, ConfigChangePhase::Reverted);
    assert_eq!(
        *opened.lock(),
        vec![
            Opened {
                serial: Some("camera-A".into()),
                node: "/dev/video7".into(),
                params: candidate
            },
            Opened {
                serial: Some(serial.into()),
                node: expected_node.into(),
                params: restored.clone()
            },
        ]
    );
    assert_eq!(engine.inner.lock().current_params, Some(restored.clone()));
    assert_eq!(engine.known_good.lock().confirmed(), Some(restored.clone()));
    assert_eq!(engine.inner.lock().intent.intended, Some(restored));
}

#[tokio::test]
async fn failed_candidate_rolls_back_the_confirmed_physical_camera_at_its_fresh_node() {
    assert_confirmed_rollback("camera-A", "/dev/video7").await;
}

/// The layout returns before a refused format change renumbers its main camera.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_layout_rolls_back_at_the_main_cameras_fresh_node() {
    use crate::engine::composition_suspend::suspend_to_secondary_projection;
    use crate::engine::internal_transition_tests::{
        healthy_session_factory, wait_for_recovery_job,
    };
    use cerastream_ipc::EngineControl;

    gstreamer::init().unwrap();
    let front = camera("camera-A", "/dev/video1");
    let rear = camera("camera-B", "/dev/video2");
    let listed = |cameras: &[DiscoveredDevice]| {
        let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
        let now = Instant::now();
        for camera in cameras {
            registry.observe_added(camera.clone(), now);
        }
        registry.flush(now);
        registry
    };
    let both = [front, rear];
    for (confirmed, change_in_wait) in [(true, false), (true, true), (false, false), (false, true)]
    {
        let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
        *engine.device_registry_guard() = listed(&both);
        engine.set_test_session_factory(healthy_session_factory());
        let layout: StartParams = serde_json::from_value(serde_json::json!({
            "pipeline":"libuvch264","input_id":both[0].id,"video_passthrough":"off",
            "audio":{"mode":"none"},"srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
            "bitrate":{"min_bitrate":500,"max_bitrate":6000},
            "composition":{"secondary_input_id":both[1].id,"layout":"pip-top-right"}
        }))
        .unwrap();
        engine.start(layout.clone()).await.unwrap();
        if confirmed {
            engine.force_known_good(layout.clone());
        } else {
            assert!(engine.known_good_confirmed().is_none());
        }
        let go = |kind, params| {
            Engine::request_internal_transition(&mut engine.inner.lock(), kind, params);
            assert!(engine.internal_transition_tick(&tokio::runtime::Handle::current()));
        };
        let alone = suspend_to_secondary_projection(&layout).unwrap();
        go(TransitionKind::Suspend, alone);
        wait_for_recovery_job(&engine).await;
        *engine.device_registry_guard() = listed(&both[1..]);
        if change_in_wait {
            let rate = serde_json::from_value(serde_json::json!({"framerate":25})).unwrap();
            let applied = engine.change_config(rate).await.unwrap();
            assert_eq!(applied.phase, ConfigChangePhase::Applied);
        }
        *engine.device_registry_guard() = listed(&both);
        let whole = engine.inner.lock().intent.intended.clone().unwrap();
        go(TransitionKind::Resume, whole);
        wait_for_recovery_job(&engine).await;
        let resumed = engine.inner.lock().current_params.clone().unwrap();
        assert_eq!(resumed.composition, layout.composition);

        let node = "/dev/video7";
        *engine.test_change_io.lock() = Some(Arc::new(TestChangeIo {
            retire: true,
            barrier: usb_identity_of(&both[0]),
            outcome: BarrierOutcome::Resolved { node: node.into() },
            start: Box::new(move |engine, params| {
                *engine.device_registry_guard() = listed(&[]);
                if params.pipeline == "usb_mjpeg" {
                    assert_eq!(params.input_id.as_deref(), Some(node));
                    return Err("the new format does not run".into());
                }
                let cameras = engine.build_cameras();
                let main = cameras
                    .iter()
                    .find(|c| Some(&c.id) == params.input_id.as_ref());
                let main =
                    main.ok_or_else(|| format!("device not found: {:?}", params.input_id))?;
                assert_eq!(main.hardware_serial.as_deref(), Some("camera-A"));
                let mut inner = engine.inner.lock();
                inner.current_params = Some(params.clone());
                inner.state = StreamState::Streaming;
                Ok(())
            }),
        }));
        let change = serde_json::json!({"pipeline":"usb_mjpeg","composition":null});
        let result = engine
            .change_config(serde_json::from_value(change).unwrap())
            .await
            .unwrap();
        assert_eq!(
            result.phase,
            ConfigChangePhase::Reverted,
            "confirmed: {confirmed}, change during wait: {change_in_wait}, {result:?}"
        );
        assert_eq!(result.state, StreamState::Streaming);
        let restored = engine.inner.lock().current_params.clone().unwrap();
        assert_eq!(restored.input_id.as_deref(), Some(node));
        assert_eq!(restored.composition, layout.composition);
        assert_eq!(restored.pipeline, layout.pipeline);
        assert_eq!(restored.framerate, resumed.framerate);
    }
}

#[tokio::test]
async fn unrelated_confirmed_camera_with_the_same_old_path_is_not_relocated() {
    assert_confirmed_rollback("camera-B", "/dev/video1").await;
}

/// Which graph opened which node, looking cameras up as a real build does. Discovery
/// lists none of them, and the graph of `refused` fails its outcome gate.
fn rebuilds(
    engine: &Engine,
    cameras: Vec<DiscoveredDevice>,
    refused: &'static str,
) -> Arc<Mutex<Vec<(String, String)>>> {
    *engine.device_registry_guard() =
        DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
    engine.inner.lock().rebuild_cameras = cameras;
    let opened = Arc::new(Mutex::new(Vec::new()));
    let original = engine.test_change_io.lock().clone().unwrap();
    let recorded = Arc::clone(&opened);
    *engine.test_change_io.lock() = Some(Arc::new(TestChangeIo {
        retire: false,
        barrier: original.barrier.clone(),
        outcome: original.outcome.clone(),
        start: Box::new(move |engine, params| {
            let cameras = engine.build_cameras();
            let camera = cameras
                .iter()
                .find(|camera| Some(&camera.id) == params.input_id.as_ref())
                .ok_or_else(|| "the camera is not here".to_string())?;
            let node = camera.path.clone().unwrap();
            recorded.lock().push((params.pipeline.clone(), node));
            if params.pipeline == refused {
                return Err("injected candidate outcome-gate failure".into());
            }
            let mut inner = engine.inner.lock();
            inner.current_params = Some(params.clone());
            inner.state = StreamState::Streaming;
            Ok(())
        }),
    }));
    opened
}

async fn apply(engine: &Engine, params: StartParams) -> ConfigChangePhase {
    let change = PreparedChange {
        intended: params.clone(),
        projection: params,
        claimed: None,
    };
    engine
        .run_change("rebuild", change, ChangeDeadlines::PRODUCTION)
        .await
        .phase
}

/// The refused H.264 graph held the camera through libuvc, so the MJPEG graph before
/// it opens the node only once it is back, where it is back, and does not wait for
/// discovery to list it there.
#[tokio::test]
async fn a_refused_libuvc_mode_rolls_back_to_the_v4l2_one_at_the_returned_node() {
    let node = "/dev/video7".to_string();
    let (engine, _) = fixture("/dev/video1", BarrierOutcome::Resolved { node });
    engine.force_known_good(request());
    let here = vec![camera("camera-A", "/dev/video1")];
    let opened = rebuilds(&engine, here, "libuvch264");

    let phase = apply(&engine, current_params()).await;

    assert_eq!(phase, ConfigChangePhase::Reverted);
    assert_eq!(
        *opened.lock(),
        [
            ("libuvch264".to_string(), "/dev/video1".to_string()),
            ("usb_mjpeg".to_string(), "/dev/video7".to_string()),
        ]
    );
    let mut restored = request();
    restored.input_id = Some("/dev/video7".into());
    assert_eq!(engine.known_good.lock().confirmed(), Some(restored));
}

/// B was plugged in again and runs on A's old number, under the ID it had. The mode switch
/// closes A, which comes back on the number of that ID, and is still A.
#[tokio::test]
async fn a_camera_back_on_the_number_of_anothers_id_is_opened_as_itself() {
    for refused in ["", "usb_mjpeg"] {
        let node = "/dev/video2".to_string();
        let (engine, _) = fixture("/dev/video1", BarrierOutcome::Resolved { node });
        engine.force_known_good(current_params());
        let b = DiscoveredDevice {
            path: Some("/dev/video1".into()),
            ..camera("camera-B", "/dev/video2")
        };
        let opened = rebuilds(&engine, vec![camera("camera-A", "/dev/video1"), b], refused);

        let phase = apply(&engine, request()).await;

        let on_a = |pipeline: &str| (pipeline.to_string(), "/dev/video2".to_string());
        let mut expected = vec![on_a("usb_mjpeg")];
        let mut settings = request();
        if !refused.is_empty() {
            expected.push(on_a("libuvch264"));
            settings = current_params();
        }
        assert_eq!(phase == ConfigChangePhase::Reverted, !refused.is_empty());
        assert_eq!(*opened.lock(), expected);
        assert_eq!(engine.known_good.lock().confirmed(), Some(settings));
        let inner = engine.inner.lock();
        let ids = inner.rebuild_cameras.iter().map(|camera| &camera.id);
        assert_eq!(ids.collect::<Vec<_>>(), ["/dev/video1", "/dev/video2"]);
    }
}

/// Two units of one model report one identity. The one the Apply moved to came back
/// under a new number; the proven one it left did not.
#[tokio::test]
async fn a_refused_switch_to_an_identical_camera_rolls_back_to_the_first_one() {
    let node = "/dev/video7".to_string();
    let (engine, _) = fixture("/dev/video1", BarrierOutcome::Resolved { node });
    engine.force_known_good(current_params());
    let here = ["/dev/video1", "/dev/video2"].map(|node| camera("camera-A", node));
    let opened = rebuilds(&engine, here.to_vec(), "usb_mjpeg");
    let mut other = request();
    other.input_id = Some("/dev/video2".into());

    let phase = apply(&engine, other).await;

    assert_eq!(phase, ConfigChangePhase::Reverted);
    assert_eq!(
        *opened.lock(),
        [
            ("usb_mjpeg".to_string(), "/dev/video7".to_string()),
            ("libuvch264".to_string(), "/dev/video1".to_string()),
        ]
    );
    assert_eq!(engine.known_good.lock().confirmed(), Some(current_params()));
}
