//! E3 r2: an idle `reload-config` writes the meter preference last, so a reload
//! dropped while that write waits for the meter has written everything else.

use std::future::Future;
use std::task::Poll;

use cerastream_core::config::PreviewEncodeMode as ConfigPreviewEncodeMode;
use cerastream_ipc::events::FailoverRatePolicy;
use cerastream_ipc::messages::{PreviewEncodeMode, ReloadAudioConfig, ReloadConfigParams};

use super::*;

const DROPPED: &str = "a reload dropped while it waits for the meter has written everything else";
const QUEUED: &str = "a request dropped while queued behind another meter job still writes";
const FIRST_POLL: &str = "a meter job takes its queue place on its call's first poll";

/// Oracle 16: a meter job takes its queue place on its call's first poll even when its
/// task has spent its cooperative budget. The second caller's task is scheduled before
/// the first job's task, so a place taken only once that task first ran would let the
/// second write land first and the first write land last.
#[test]
fn a_meter_job_takes_its_queue_place_on_its_first_poll_with_no_budget_left() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let _entered = runtime.enter();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let (mut entering, mut applied) = seam::arm(&engine.audio_meter);
    let meter = hold(&engine, Lock::Meter);
    runtime.block_on(async {
        let second = {
            let engine = Arc::clone(&engine);
            tokio::spawn(async move { engine.set_meter_preference(Some(PICK_B.into())).await })
        };
        for _ in 0..1024 {
            if !tokio::task::coop::has_budget_remaining() {
                break;
            }
            tokio::task::coop::consume_budget().await;
        }
        assert!(
            !tokio::task::coop::has_budget_remaining(),
            "the task has spent its budget"
        );
        let mut first = std::pin::pin!(engine.set_meter_preference(Some(PICK_A.into())));
        std::future::poll_fn(|cx| {
            let _ = first.as_mut().poll(cx);
            Poll::Ready(())
        })
        .await;
        for call in ["first", "second"] {
            let queued = timeout(WAIT, entering.recv()).await;
            assert!(
                matches!(queued, Ok(Some(()))),
                "the {call} job is submitted"
            );
        }
        drop(second);
    });
    drop(meter);
    runtime.block_on(async {
        for write in ["first", "second"] {
            let landed = timeout(WAIT, applied.recv()).await;
            assert!(matches!(landed, Ok(Some(()))), "the {write} write lands");
        }
    });
    let preferred = engine
        .audio_meter
        .lock()
        .preferred_device()
        .map(str::to_owned);
    assert_eq!(preferred.as_deref(), Some(PICK_B), "{FIRST_POLL}");
}

fn preference_reload(device: &str) -> ReloadConfigParams {
    ReloadConfigParams {
        live_only: None,
        stream_id: None,
        bitrate: None,
        srt: None,
        audio: Some(ReloadAudioConfig {
            backend: None,
            delay_ms: None,
            delay_ms_signed: None,
            meter_device: Some(Some(device.into())),
        }),
        preview_encode: None,
        failover_rate_policy: None,
    }
}

/// Oracle 13: a first meter job holds the turn while the meter is held; an idle reload
/// queued behind it is dropped once its job has entered the queue. Once the meter is
/// free both writes land, the dropped one last: its place in the queue outlives it.
#[test]
fn a_reload_dropped_while_queued_behind_another_meter_job_still_writes() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let _entered = runtime.enter();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let (mut entering, mut applied) = seam::arm(&engine.audio_meter);
    let meter = hold(&engine, Lock::Meter);
    let first = {
        let engine = Arc::clone(&engine);
        runtime.spawn(async move { engine.set_meter_preference(Some(PICK_A.into())).await })
    };
    runtime.block_on(async {
        let queued = timeout(WAIT, entering.recv()).await;
        assert!(
            matches!(queued, Ok(Some(()))),
            "the first job enters the meter queue"
        );
        let dropped = timeout(WAIT, async {
            tokio::select! {
                biased;
                _ = engine.reload_config_impl(preference_reload(PICK_B)) => {
                    panic!("the reload waits behind the first job")
                }
                _ = entering.recv() => {}
            }
        })
        .await;
        dropped.expect("the reload enters the meter queue behind the first job");
    });
    drop(meter);
    runtime.block_on(async {
        for write in ["first", "dropped"] {
            let landed = timeout(WAIT, applied.recv()).await;
            assert!(
                matches!(landed, Ok(Some(()))),
                "{QUEUED}: the {write} write lands"
            );
        }
        let first = timeout(WAIT, first).await;
        assert!(matches!(first, Ok(Ok(Ok(())))), "the first job succeeds");
    });
    let preferred = engine
        .audio_meter
        .lock()
        .preferred_device()
        .map(str::to_owned);
    assert_eq!(preferred.as_deref(), Some(PICK_B), "{QUEUED}");
}

/// Oracle 10: an idle reload is dropped once its meter write waits for a held meter.
/// The preview encoder and the failover policy are written by then; the meter write
/// still lands once the meter is free, because its job owns its turn. An idle delay
/// writes nothing (there is no session), so it is not observed here.
#[test]
fn a_dropped_idle_reload_has_written_everything_but_the_meter() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let _entered = runtime.enter();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let (mut entering, mut applied) = seam::arm(&engine.audio_meter);
    let meter = hold(&engine, Lock::Meter);
    let params = ReloadConfigParams {
        live_only: None,
        stream_id: None,
        bitrate: None,
        srt: None,
        audio: Some(ReloadAudioConfig {
            backend: None,
            delay_ms: None,
            delay_ms_signed: None,
            meter_device: Some(Some(PICK_A.into())),
        }),
        preview_encode: Some(PreviewEncodeMode::Software),
        failover_rate_policy: Some(FailoverRatePolicy::Adapt),
    };
    runtime.block_on(async {
        let dropped = timeout(WAIT, async {
            tokio::select! {
                biased;
                _ = engine.reload_config_impl(params) => panic!("the reload waits for the held meter"),
                _ = entering.recv() => {}
            }
        })
        .await;
        dropped.expect("the reload reaches the meter wait");
    });
    assert_eq!(
        engine.cfg.lock().preview.preview_encode,
        ConfigPreviewEncodeMode::Software,
        "{DROPPED}"
    );
    assert_eq!(
        engine.inner.lock().failover_rate_policy,
        FailoverRatePolicy::Adapt,
        "{DROPPED}"
    );
    drop(meter);
    runtime.block_on(async {
        let landed = timeout(WAIT, applied.recv()).await;
        assert!(
            matches!(landed, Ok(Some(()))),
            "the dropped reload's meter write lands once the meter is free"
        );
    });
    assert_eq!(engine.audio_meter.lock().preferred_device(), Some(PICK_A));
}
