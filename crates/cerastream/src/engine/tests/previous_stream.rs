use std::fs;
use std::io;
use std::sync::mpsc;

use cerastream_ipc::events::StopCause;
use cerastream_ipc::messages::PreviousStream;
use tokio::sync::oneshot;

use super::*;
use crate::notify::{Notifier, State};
use crate::run::{pet_watchdog, WatchdogTick};
use crate::stream_history::{replace_record, Writer};
use crate::watchdog::WatchdogSchedule;

const BUDGET: Duration = Duration::from_secs(5);

fn attach(
    engine: &Engine,
    path: PathBuf,
    replace: impl FnMut(&std::path::Path, &PreviousStream) -> io::Result<()> + Send + 'static,
) -> Writer {
    let (publisher, writer, _reports) = Writer::spawn(path, 2, replace).unwrap();
    engine.bus.get().unwrap().set_stream_history(publisher);
    writer
}

async fn snapshot(peer: &mut Peer) -> Value {
    let reply = peer
        .call(
            "subscribe-events",
            json!({"topics":["status"],"snapshot":true,"authority":true}),
        )
        .await;
    assert_eq!(reply["result"]["subscribed"], json!(["status"]), "{reply}");
    peer.next().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e1_e2_persist_cause_before_native_teardown_and_then_preserve_the_outcome() {
    let (engine, _, server) = setup();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("last-stream.json");
    let (saved, mut writes) = tokio::sync::mpsc::unbounded_channel();
    let writer = attach(&engine, path.clone(), move |path, record| {
        replace_record(path, record)?;
        saved.send(()).unwrap();
        Ok(())
    });
    let (release, wait) = oneshot::channel();
    let entered = Arc::new(Notify::new());
    let transport = Arc::new(GatedRetire(GatedConnect {
        entered: entered.clone(),
        release: parking_lot::Mutex::new(Some(wait)),
        closed: Arc::new(AtomicUsize::new(0)),
    }));
    engine.set_test_session_factory(Arc::new(move || Ok(Session::fake(transport.clone()))));

    let mut operator = Peer::connect(&server).await;
    let id = operator.prepare().await;
    assert_eq!(
        operator.call("start", start_with(&id)).await["result"]["attempt_id"],
        id
    );
    let mut observer = Peer::connect(&server).await;
    snapshot(&mut observer).await;
    operator
        .send("stop", json!({"attempt_id":id,"cause":"operator"}))
        .await;
    timeout(BUDGET, entered.notified()).await.unwrap();
    timeout(BUDGET, writes.recv())
        .await
        .unwrap()
        .expect("cause not written");
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
        json!({"instance_id":cerastream_ipc::instance_id(), "stream_id":id, "cause":"operator"})
    );

    release.send(()).unwrap();
    assert_eq!(operator.next().await["result"]["outcome"], "released");
    let end = timeout(BUDGET, async {
        loop {
            let frame = observer.next().await;
            if frame["params"]["vacant"] == true {
                break frame["params"]["last_end"].clone();
            }
        }
    })
    .await
    .unwrap();
    timeout(BUDGET, writes.recv())
        .await
        .unwrap()
        .expect("end not written");
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
        json!({"instance_id":cerastream_ipc::instance_id(), "stream_id":id, "cause":"operator",
               "end":{"outcome":"released","live_ms":end["live_ms"]}})
    );
    assert_eq!(end["stream_id"], id);
    assert!(end["live_ms"].is_u64(), "{end}");
    assert!(writer.drain(engine.bus.get().unwrap(), BUDGET));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e3_held_writer_cannot_stall_targeted_stop_vacancy_watchdog_or_writer_drain() {
    struct NotifyPings(mpsc::Sender<State>);

    impl Notifier for NotifyPings {
        fn notify(&self, state: State) -> io::Result<()> {
            self.0.send(state).map_err(io::Error::other)
        }
    }

    let (engine, _, server) = setup();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("last-stream.json");
    let (entered, in_write) = oneshot::channel();
    let (unblock, held) = mpsc::channel();
    let mut barrier = Some((entered, held));
    let writer = attach(&engine, path.clone(), move |path, record| {
        if let Some((entered, held)) = barrier.take() {
            entered.send(()).unwrap();
            held.recv_timeout(BUDGET).unwrap();
        }
        replace_record(path, record)
    });
    let mut peer = Peer::connect(&server).await;
    let id = peer.prepare().await;
    assert_eq!(
        peer.call("start", start_with(&id)).await["result"]["attempt_id"],
        id
    );
    peer.send("stop", json!({"attempt_id":id,"cause":"operator"}))
        .await;
    timeout(BUDGET, in_write)
        .await
        .expect("writer never entered write")
        .unwrap();
    assert_eq!(peer.next().await["result"]["outcome"], "released");
    let view = authority_view(&server).await;
    assert_eq!(view["vacant"], true, "{view}");
    assert_eq!(view["last_end"]["stream_id"], id);

    let (ping, pings) = mpsc::channel();
    let mut schedule = WatchdogSchedule::new();
    let cadence = Duration::from_millis(100);
    for now in [Duration::ZERO, cadence] {
        pet_watchdog(
            &engine,
            &NotifyPings(ping.clone()),
            &mut schedule,
            WatchdogTick {
                elapsed: now,
                interval: cadence,
                stalled: false,
            },
        );
        assert_eq!(pings.recv_timeout(BUDGET).unwrap(), State::Watchdog);
    }
    assert!(!path.exists(), "the writer must still be held");
    assert!(!writer.drain(engine.bus.get().unwrap(), Duration::from_millis(10)));
    unblock.send(()).unwrap();
}

#[tokio::test]
async fn e5_only_the_end_made_by_shutdown_itself_is_suppressed() {
    for (cause, during_drain) in [
        (None, false),
        (Some("engine"), false),
        (Some("engine"), true),
        (Some("operator"), true),
    ] {
        let (engine, _, server) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("last-stream.json");
        let writer = attach(&engine, path.clone(), replace_record);
        let mut peer = Peer::connect(&server).await;
        let id = peer.prepare().await;
        assert_eq!(
            peer.call("start", start_with(&id)).await["result"]["attempt_id"],
            id
        );
        let shutdown = if during_drain {
            // Order an already-admitted job with shutdown without putting a
            // timing guess between sealing and the genuine engine end.
            let permit = engine.lifecycle_permit().unwrap();
            let shutdown = tokio::spawn({
                let engine = engine.clone();
                async move { engine.shutdown().await }
            });
            timeout(BUDGET, async {
                while engine.lifecycle_permit().is_ok() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let target = cerastream_ipc::start_attempt::StartAttemptId::try_from(
                id.as_str().unwrap().to_owned(),
            )
            .unwrap();
            if cause == Some("engine") {
                engine
                    .cancel_start(cerastream_ipc::start_attempt::CancelStart { attempt_id: target })
                    .await
                    .unwrap();
            } else {
                let reply = engine
                    .stop(Some(cerastream_ipc::messages::StopParams {
                        attempt_id: Some(target),
                        cause: Some(StopCause::Operator),
                        reason: None,
                        discard_change: None,
                    }))
                    .await
                    .unwrap();
                assert_eq!(
                    reply.outcome,
                    Some(cerastream_ipc::messages::TargetedStopOutcome::Released)
                );
            }
            drop(permit);
            Some(shutdown)
        } else {
            if cause == Some("engine") {
                let response = peer.call("cancel-start", json!({"attempt_id":id})).await;
                assert_eq!(response["result"]["attempt_id"], id, "{response}");
            }
            engine.shutdown().await;
            None
        };
        if let Some(shutdown) = shutdown {
            timeout(BUDGET, shutdown).await.unwrap().unwrap();
        }
        assert!(writer.drain(engine.bus.get().unwrap(), BUDGET));
        let view = authority_view(&server).await;
        assert_eq!(view["last_end"]["stream_id"], id);
        assert_eq!(view["last_end"]["cause"], cause.unwrap_or("engine"));
        if let Some(cause) = cause {
            let record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(record["stream_id"], id);
            assert_eq!(record["cause"], cause);
            assert_eq!(record["end"]["outcome"], "released");
        } else {
            assert!(!path.exists(), "teardown-only end must not create history");
        }
    }
}
