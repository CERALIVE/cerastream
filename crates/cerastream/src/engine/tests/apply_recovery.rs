//! Start real camera sessions and cross the same state and edit axes for legacy
//! and shape-aware clients. Exactly one failed connection exercises rollback.
use super::*;
use serde_json::json;

/// Refuses the next connection when `.0` is set. The engine only makes one if the open one is
/// down, so it is down from then on until a connection succeeds (`.1`).
#[derive(Default)]
struct RejectOnce(AtomicBool, AtomicBool);
impl Transport for RejectOnce {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        let refused = self.0.swap(false, Ordering::SeqCst);
        self.1.store(refused, Ordering::SeqCst);
        if refused {
            return Err(TransportError::Connect(-1));
        }
        Ok(())
    }
    fn send(&self, data: &[u8]) -> Result<usize, TransportError> {
        Ok(data.len())
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        if self.0.load(Ordering::SeqCst) || self.1.load(Ordering::SeqCst) {
            return Err(TransportError::NotConnected);
        }
        Ok(TransportStats::default())
    }
    fn stop(&self) {}
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    Primary,
    Degraded,
    AdaptQueued,
    BackupLive,
    Both,
    FrontOnly,
    RestoreQueued,
    Harbor,
    RecoveryQueued,
    Lost,
}
use Stage::*;

async fn arrange(
    fixture: &Fixture,
    stage: Stage,
    vertical: bool,
    transport: Arc<RejectOnce>,
) -> Backup {
    let pair = Backup::live(
        fixture,
        true,
        false,
        vertical,
        transport,
        |id, w, h, fps| {
            // Every size and rate that an edit asks for.
            let mode = |(w, h), rate| CapsEntry::new("image/jpeg").dims(w, h).framerate(rate);
            let at = |size| [fps, "25/1"].map(|rate| mode(size, rate));
            let modes = [(w, h), (852, 480)].into_iter().flat_map(at);
            DiscoveredDevice::video(id, id).with_caps_entries(modes.collect())
        },
    )
    .await;
    if stage == Primary {
        return pair;
    }
    let since = pair.lose_front();
    let engine = &pair.engine;
    engine.rate_adapt_tick_at(
        since + Duration::from_millis(if stage == Degraded { 4999 } else { 5000 }),
    );
    if matches!(stage, Degraded | AdaptQueued) {
        return pair;
    }
    run_pending(engine).await;
    match stage {
        BackupLive => {}
        Lost => {
            *engine.device_registry_guard() = registry_with_devices(vec![]);
            engine.capture_rebind_tick();
        }
        _ => {
            pair.rejoin();
            if stage == FrontOnly {
                *engine.device_registry_guard() = registry_with_devices(vec![pair.front.clone()]);
                engine.capture_rebind_tick();
            }
            if matches!(stage, RestoreQueued | Harbor | RecoveryQueued) {
                pair.queue_restore();
                if stage != RestoreQueued {
                    refuse_primary_build(&pair);
                    run_pending(engine).await;
                    if stage == RecoveryQueued {
                        engine.rate_adapt_tick_at(Instant::now());
                    }
                }
            }
        }
    }
    pair
}

fn queue(engine: &Engine) -> Option<(TransitionKind, u64, StartParams)> {
    engine
        .inner
        .lock()
        .intent
        .pending
        .as_ref()
        .map(|p| (p.kind, p.generation, p.projection.clone()))
}

fn edits() -> [(&'static str, serde_json::Value); 10] {
    [
        ("fps", json!({"framerate":25})),
        ("profile", json!({"pipeline":"auto"})),
        ("tier", json!({"resolution":"852x480"})),
        ("shape", json!({"picture_shape":"widescreen"})),
        (
            "mixed",
            json!({"picture_shape":"widescreen","resolution":"852x480"}),
        ),
        ("auto", json!({"pipeline":"auto","input_id":null})),
        ("front", json!({"input_id":"front"})),
        ("rear", json!({"input_id":"rear"})),
        ("absent", json!({"input_id":"offline"})),
        ("policy", json!({"failover_rate_policy":"retime"})),
    ]
}

fn initial(stage: Stage, vertical: bool) -> (&'static str, &'static str) {
    let id = match stage {
        Primary | FrontOnly => "front",
        Harbor | RecoveryQueued | Lost => "standby",
        _ => "rear",
    };
    let full = matches!(stage, Primary | Degraded | AdaptQueued)
        || (!vertical && matches!(stage, Harbor | RecoveryQueued));
    let size = match (vertical, full) {
        (true, true) => "1080x1920",
        (true, false) => "720x1280",
        (false, true) => "1920x1080",
        (false, false) => "1280x720",
    };
    (id, size)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn black_refuses_every_apply_without_touching_the_graph_or_recovery() {
    let mut failures = Vec::new();
    for stage in [Harbor, RecoveryQueued, Lost] {
        for vertical in [true, false] {
            for (kind, delta) in edits() {
                let fixture = Fixture::new();
                let pair = arrange(&fixture, stage, vertical, Arc::default()).await;
                let engine = &pair.engine;
                let before = on_air(engine).unwrap();
                assert_eq!(
                    (before.0.as_str(), before.1.as_str()),
                    initial(stage, vertical)
                );
                let generation = engine.inner.lock().counter;
                let pending = queue(engine);
                assert_eq!(pending.is_some(), stage == RecoveryQueued);
                let result = engine
                    .change_config(serde_json::from_value(delta).unwrap())
                    .await;
                if !matches!(&result,Err(EngineError::ParamsInvalid(reason)) if reason.contains("no camera is available") && reason.contains("try again"))
                    || engine.inner.lock().counter != generation
                    || queue(engine) != pending
                    || on_air(engine).as_ref() != Some(&before)
                {
                    failures.push(format!("{stage:?} {vertical} {kind}: {result:?}"));
                } else {
                    if stage == Lost {
                        pair.rejoin();
                        assert_ne!(on_air(engine).unwrap().0, "standby");
                    } else {
                        engine.rate_adapt_tick_at(Instant::now());
                        run_pending(engine).await;
                        assert_eq!(on_air(engine).unwrap().0, "rear");
                    }
                }
                if on_air(engine).is_some() {
                    engine.stop(None).await.unwrap();
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

async fn exercise(
    stage: Stage,
    vertical: bool,
    fail: bool,
    kind: &str,
    delta: serde_json::Value,
) -> Option<String> {
    let fixture = Fixture::new();
    let transport = Arc::new(RejectOnce::default());
    let pair = arrange(&fixture, stage, vertical, transport.clone()).await;
    let engine = &pair.engine;
    let (camera, size) = initial(stage, vertical);
    let before = on_air(engine).unwrap();
    assert_eq!((before.0.as_str(), before.1.as_str()), (camera, size));
    let pending = queue(engine);
    let generation = engine.inner.lock().counter;
    let pick = delta["input_id"].as_str();
    let unavailable = pick.is_some_and(|id| !before.2.iter().any(|live| live == id));
    transport.0.store(fail, Ordering::SeqCst);
    let reply = engine
        .change_config(serde_json::from_value(delta.clone()).unwrap())
        .await;
    let live = on_air(engine);
    let queued = queue(engine);
    let expected_size = match (kind, fail) {
        (_, true) => size,
        ("tier", false) if vertical => "480x852",
        ("mixed" | "tier", false) => "852x480",
        ("shape", false) if matches!(stage, BackupLive | Both | FrontOnly | RestoreQueued) => {
            "1280x720"
        }
        ("shape", false) => "1920x1080",
        _ => size,
    };
    let expected_id = if fail { camera } else { pick.unwrap_or(camera) };
    let expected_queue = pending
        .as_ref()
        .map(|p| p.0)
        .filter(|q| fail || (pick.is_none() && !(kind == "policy" && *q == TransitionKind::Adapt)));
    let correct = if unavailable {
        reply.is_err()
            && live.as_ref() == Some(&before)
            && pending == queued
            && engine.inner.lock().counter == generation
    } else {
        let phase = if fail {
            ConfigChangePhase::Reverted
        } else {
            ConfigChangePhase::Applied
        };
        let inner = engine.inner.lock();
        let retained = queued.as_ref().map(|q| q.0) == expected_queue
            && queued.as_ref().is_none_or(|(_, g, _)| *g == inner.counter);
        let picked = fail
            || pick.is_none()
            || (inner.intent.suspension.is_none()
                && inner.intent.intended.as_ref().unwrap().input_id.as_deref() == pick);
        reply
            .as_ref()
            .is_ok_and(|r| r.phase == phase && r.state == StreamState::Streaming)
            && retained
            && picked
            && live
                .as_ref()
                .is_some_and(|(id, pixels, _)| id == expected_id && pixels == expected_size)
    };
    if correct && !unavailable {
        if let Some((_, _, params)) = &queued {
            let target = if stage == AdaptQueued {
                "rear"
            } else {
                "front"
            };
            let normal = if stage == AdaptQueued {
                BackupLive
            } else {
                Primary
            };
            let pixels = match (kind, fail, stage) {
                ("tier" | "mixed", false, _) => expected_size,
                ("shape", false, AdaptQueued) => "1280x720",
                ("shape", false, _) => "1920x1080",
                _ => initial(normal, vertical).1,
            };
            let actual = params.locked_size.as_ref().or(params.resolution.as_ref());
            assert_eq!(
                actual.map(String::as_str),
                Some(pixels),
                "{stage:?} {kind} rollback={fail}"
            );
            assert_eq!(params.input_id.as_deref(), Some(target));
            assert_eq!(
                params.framerate,
                Some(if !fail && kind == "fps" { 25.0 } else { 30.0 })
            );
        }
    }
    let error=(!correct).then(||format!(
        "{stage:?} vertical={vertical} {kind} rollback={fail}: {reply:?}, air={live:?}, pending={:?}",
        queued.as_ref().map(|q|(q.0,q.1))
    ));
    if live.is_some() {
        engine.stop(None).await.unwrap();
    }
    error
}

async fn matrix(stages: &[Stage]) {
    let mut failures = vec![];
    for &stage in stages {
        for vertical in [true, false] {
            for (kind, delta) in edits() {
                for fail in [false, true] {
                    if fail && matches!(kind, "absent") {
                        continue;
                    }
                    if let Some(error) = exercise(stage, vertical, fail, kind, delta.clone()).await
                    {
                        failures.push(error);
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn before_adaptation() {
    matrix(&[Primary, Degraded, AdaptQueued]).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn while_adapted() {
    matrix(&[BackupLive, Both]).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn while_restoring() {
    matrix(&[FrontOnly, RestoreQueued]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shape_apply_limits_only_the_backup_before_and_after_adapt() {
    use cerastream_ipc::messages::ChangeReceipt;
    use ConfigChangePhase::{Applied, Reverted};

    for stage in [AdaptQueued, BackupLive] {
        for (shape, phase, rear, front) in [
            ("widescreen", Reverted, "720x1280", "1080x1920"),
            ("widescreen", Applied, "1280x720", "1920x1080"),
            ("vertical", Applied, "720x1280", "1080x1920"),
        ] {
            let fixture = Fixture::new();
            let transport = Arc::new(RejectOnce::default());
            let pair = arrange(&fixture, stage, true, transport.clone()).await;
            let engine = &pair.engine;
            let stream = engine.inner.lock().current_stream().unwrap().0;
            transport.0.store(phase == Reverted, Ordering::SeqCst);
            let delta = json!({
                "picture_shape":shape,"stream_id":stream,"attempt_id":"shape","receipt":true
            });
            let reply = engine
                .change_config(serde_json::from_value(delta).unwrap())
                .await
                .unwrap();
            assert_eq!(reply.phase, phase, "{stage:?} {shape}: {reply:?}");
            assert_eq!(reply.locked_size.as_deref(), Some(front));
            assert_eq!(
                engine
                    .inner
                    .lock()
                    .stop_ledger
                    .change
                    .receipts
                    .lookup(&stream, "shape"),
                ChangeReceipt::Settled {
                    phase,
                    reason: reply.reason,
                    locked_size: Some(front.into()),
                }
            );
            if stage == AdaptQueued {
                run_pending(engine).await;
            }
            pair.check("rear", rear, 30);
            pair.restore(false).await;
            pair.check("front", front, 30);
            engine.stop(None).await.unwrap();
        }
    }
}

// A pending flag is not enough: execute the work or advance the dwell past
// its deadline, then inspect the session which actually won the gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_work_and_return_dwell_use_the_last_accepted_edit() {
    for stage in [FrontOnly, Both, Degraded, AdaptQueued, RestoreQueued] {
        for vertical in [true, false] {
            let fixture = Fixture::new();
            let pair = arrange(&fixture, stage, vertical, Arc::default()).await;
            let engine = &pair.engine;
            let result = engine
                .change_config(serde_json::from_value(json!({"framerate":25})).unwrap())
                .await
                .unwrap();
            assert_eq!(result.phase, ConfigChangePhase::Applied);
            engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(8));
            let adapt = matches!(stage, Degraded | AdaptQueued);
            assert_eq!(
                queue(engine).map(|p| p.0),
                Some(if adapt {
                    TransitionKind::Adapt
                } else {
                    TransitionKind::Restore
                }),
                "{stage:?} vertical={vertical}"
            );
            run_pending(engine).await;
            let live = on_air(engine).unwrap();
            let expected = initial(if adapt { BackupLive } else { Primary }, vertical);
            assert_eq!((live.0.as_str(), live.1.as_str()), expected, "{stage:?}");
            assert_eq!(
                engine
                    .inner
                    .lock()
                    .session
                    .as_ref()
                    .unwrap()
                    .encode_framerate,
                25.0
            );
            engine.stop(None).await.unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_pick_survives_the_restore_deadline() {
    for vertical in [true, false] {
        let fixture = Fixture::new();
        let pair = arrange(&fixture, RestoreQueued, vertical, Arc::default()).await;
        let engine = &pair.engine;
        let result = engine
            .change_config(serde_json::from_value(json!({"input_id":"rear"})).unwrap())
            .await
            .unwrap();
        assert_eq!(result.phase, ConfigChangePhase::Applied);
        engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(8));
        assert!(queue(engine).is_none());
        let live = on_air(engine).unwrap();
        assert_eq!(
            (live.0.as_str(), live.1.as_str()),
            initial(BackupLive, vertical)
        );
        engine.stop(None).await.unwrap();
    }
}

/// A failed edit during recovery reverts to the camera on air and keeps recovery,
/// whatever failed: here the backup itself cannot play the new settings, with the
/// primary still lost or already back. The edit is not a pick, so it never ends
/// recovery early on the primary, which returns only through Restore.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_the_backup_cannot_play_reverts_and_keeps_recovery() {
    let mut failures = Vec::new();
    for stage in [BackupLive, Both] {
        for vertical in [true, false] {
            let fixture = Fixture::new();
            let pair = arrange(&fixture, stage, vertical, Arc::default()).await;
            let engine = &pair.engine;
            let (camera, size) = initial(stage, vertical);
            let pending = queue(engine).map(|(kind, _, _)| kind);
            *pair.refuse.lock() = Some("rear");
            let reply = engine
                .change_config(serde_json::from_value(json!({"framerate":25})).unwrap())
                .await;
            let live = on_air(engine);
            let queued = queue(engine).map(|(kind, _, _)| kind);
            let state = engine.inner.lock().state;
            if live.is_some() {
                engine.stop(None).await.unwrap();
            }
            let correct = reply
                .as_ref()
                .is_ok_and(|r| r.phase == ConfigChangePhase::Reverted)
                && state == StreamState::Streaming
                && live
                    .as_ref()
                    .is_some_and(|(id, pixels, _)| id == camera && pixels == size)
                && queued == pending;
            if !correct {
                failures.push(format!(
                    "{stage:?} vertical={vertical}: {reply:?}, air={live:?}, queue={queued:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[path = "camera_selection.rs"]
mod camera_selection;

#[path = "early_rollback.rs"]
mod early_rollback;
