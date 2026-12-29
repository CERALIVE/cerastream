//! Engine lifecycle authority (`lifecycle-authority`): ordered lifecycle frames,
//! stream identity, vacancy, targeted Stop and recorded ends, through the real
//! IPC server.

use std::sync::atomic::AtomicU64;
use std::sync::mpsc;

use cerastream_core::liveness::FrameLiveness;
use cerastream_ipc::events::{StopCause, TransitionKind};
use cerastream_ipc::messages::{StopParams, TargetedStopOutcome};
use cerastream_ipc::start_attempt::StartAttemptId;

use super::*;

#[path = "authority_reader.rs"]
mod authority_reader;
#[path = "operator_tail.rs"]
mod operator_tail;
#[path = "authority_recovery_unlock.rs"]
mod recovery_unlock;
#[path = "authority_snapshot_encode.rs"]
mod snapshot_encode;
#[path = "stop_camera.rs"]
mod stop_camera;
#[path = "stop_cut_in.rs"]
mod stop_cut_in;
#[path = "stop_cut_in_review.rs"]
mod stop_cut_in_review;
#[path = "stop_preview_undo.rs"]
mod stop_preview_undo;
#[path = "stop_slice1.rs"]
mod stop_slice1;
#[path = "stop_stageb.rs"]
mod stop_stageb;
#[path = "stop_stageb_guard.rs"]
mod stop_stageb_guard;

const AUTHORITY: [&str; 2] = ["status", "error"];
const NEVER_SEEN: &str = "f40cf49d-8284-4fab-b1b5-91e11b77432b";

/// An authority subscriber: its snapshot, then lifecycle frames only.
pub(super) async fn observe(server: &Server) -> (Peer, Value) {
    let mut peer = Peer::connect(server).await;
    let snapshot = start_observing(&mut peer).await;
    (peer, snapshot)
}

async fn start_observing(peer: &mut Peer) -> Value {
    subscribe(
        peer,
        json!({"topics":AUTHORITY,"snapshot":true,"authority":true}),
    )
    .await;
    let snapshot = peer.next().await["params"].clone();
    assert_eq!(snapshot["snapshot"], true, "{snapshot}");
    snapshot
}

/// The engine's lifecycle facts right now, through a fresh authority snapshot.
pub(super) async fn view(server: &Server) -> Value {
    authority_view(server).await
}

pub(super) fn assert_view(view: &Value, state: &str, stream: Option<&Value>, vacant: bool) {
    assert_eq!(view["state"], state, "{view}");
    assert_eq!(view.get("stream_id"), stream, "{view}");
    assert_eq!(view["vacant"], vacant, "{view}");
}

pub(super) fn assert_end(view: &Value, stream: &Value, outcome: &str, cause: &str) {
    let end = &view["last_end"];
    assert_eq!(end["stream_id"], *stream, "{view}");
    assert_eq!(end["outcome"], outcome, "{view}");
    assert_eq!(end["cause"], cause, "{view}");
    assert!(end["live_ms"].is_u64(), "live time is reported: {view}");
}

/// Read lifecycle frames until one matches; every status frame is a lifecycle
/// fact. Other subscribed topics (errors) pass through and are skipped.
pub(super) async fn until(peer: &mut Peer, matches: impl Fn(&Value) -> bool) -> Value {
    loop {
        let frame = peer.next().await["params"].clone();
        if frame["type"] != "status" {
            continue;
        }
        assert!(
            frame.get("vacant").is_some(),
            "not a lifecycle frame: {frame}"
        );
        if matches(&frame) {
            return frame;
        }
    }
}

/// Like [`until`], while driving the retirement reaper the run loop would drive.
/// One read is pinned for the whole wait, so a tick never cancels a partial line.
pub(super) async fn until_reaping(
    engine: &Engine,
    peer: &mut Peer,
    matches: impl Fn(&Value) -> bool,
) -> Value {
    let result = {
        let found = until(peer, matches);
        tokio::pin!(found);
        let mut tick = tokio::time::interval(Duration::from_millis(2));
        timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    frame = &mut found => return frame,
                    _ = tick.tick() => engine.session_retirement_tick(),
                }
            }
        })
        .await
    };
    result.unwrap_or_else(|elapsed| {
        peer.panic_on_timeout("the expected lifecycle frame never arrived", elapsed)
    })
}

/// A barrier on one session build: the test sees it entered, then releases it.
pub(super) struct BuildGate {
    pub(super) entered: mpsc::Receiver<()>,
    pub(super) release: mpsc::Sender<()>,
}

/// Healthy fake sessions (they pass the outcome gate); build number `gated`
/// (1-based) blocks until the test releases it, and `failing` builds fail
/// their connect.
pub(super) fn gated_factory(
    gated: usize,
    failing: &'static [usize],
) -> (Arc<SessionFactory>, BuildGate) {
    let builds = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let gate = Arc::new(parking_lot::Mutex::new(Some((entered_tx, release_rx))));
    let factory: Arc<SessionFactory> = Arc::new(move || {
        let build = builds.fetch_add(1, Ordering::SeqCst) + 1;
        if build == gated {
            let held = gate.lock().take();
            if let Some((entered, release)) = held {
                tokio::task::block_in_place(|| {
                    entered.send(()).unwrap();
                    release.recv_timeout(Duration::from_secs(10)).unwrap();
                });
            }
        }
        let transport: Arc<dyn Transport> = Arc::new(BuildTransport {
            fail: failing.contains(&build),
        });
        let liveness = Arc::new(FrameLiveness::new(0, 0));
        liveness.record(0);
        liveness.record(1);
        Ok(Session::fake_with_gate(
            transport,
            Arc::new(AtomicU64::new(2)),
            liveness,
        ))
    });
    (factory, BuildGate { entered, release })
}

struct BuildTransport {
    fail: bool,
}

impl Transport for BuildTransport {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        if self.fail {
            Err(TransportError::Connect(-1))
        } else {
            Ok(())
        }
    }
    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        Ok(payload.len())
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotConnected)
    }
    fn stop(&self) {}
}

pub(super) fn gated_setup(
    gated: usize,
    failing: &'static [usize],
) -> (Arc<Engine>, Server, BuildGate) {
    gstreamer::init().unwrap();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let (factory, gate) = gated_factory(gated, failing);
    engine.set_test_session_factory(factory);
    engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 2_000,
        build_ms: 10_000,
        connect_ms: 10_000,
        play_ms: 10_000,
        gate_ms: 60,
    });
    let server = Server::new(engine.clone());
    (engine, server, gate)
}

pub(super) fn request_transition(engine: &Arc<Engine>, kind: TransitionKind) {
    {
        let mut inner = engine.inner.lock();
        let projection = inner.current_params.clone().expect("a live stream");
        Engine::request_internal_transition(&mut inner, kind, projection);
    }
    assert!(engine.internal_transition_tick(&tokio::runtime::Handle::current()));
}

pub(super) async fn entered(gate: &BuildGate) {
    let entered = &gate.entered;
    tokio::task::block_in_place(|| entered.recv_timeout(Duration::from_secs(5)))
        .expect("the gated build was not entered");
}

async fn start_scoped(operator: &mut Peer) -> Value {
    let id = operator.prepare().await;
    let reply = operator.call("start", start_with(&id)).await;
    assert_eq!(reply["result"]["attempt_id"], id, "{reply}");
    id
}

async fn start_legacy(server: &Server, operator: &mut Peer) -> Value {
    let reply = operator
        .call("start", serde_json::to_value(race_start_params()).unwrap())
        .await;
    assert_eq!(reply["result"]["state"], "streaming", "{reply}");
    assert_eq!(
        reply["result"].get("attempt_id"),
        None,
        "a legacy Start reply is unchanged: {reply}"
    );
    let id = view(server).await["stream_id"].clone();
    assert!(id.is_string(), "a legacy Start has an engine id");
    id
}

/// Retire a stream through an internal transition whose teardown times out: the
/// transition ends terminally and the identity stays in the pending slot. The
/// returned sender releases the held teardown; with `fail` that release fails.
async fn retained_by_transition(
    legacy: bool,
    fail: bool,
) -> (Arc<Engine>, Server, Peer, Value, Peer, oneshot::Sender<()>) {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = if legacy {
        start_legacy(&server, &mut operator).await
    } else {
        start_scoped(&mut operator).await
    };
    let (release, held) = oneshot::channel::<()>();
    engine.inner.lock().session.as_mut().unwrap().audio_thread =
        Some(std::thread::spawn(move || {
            if held.blocking_recv().is_ok() {
                assert!(!fail, "injected teardown worker failure");
            }
        }));
    engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 0,
        ..ChangeDeadlines::PRODUCTION
    });
    let (mut observer, _) = observe(&server).await;
    request_transition(&engine, TransitionKind::Suspend);
    let idle = until(&mut observer, |frame| frame["state"] == "idle").await;
    assert_view(&idle, "idle", Some(&id), false);
    (engine, server, operator, id, observer, release)
}

fn targeted(id: &Value, cause: StopCause) -> Option<StopParams> {
    Some(StopParams {
        reason: None,
        attempt_id: Some(serde_json::from_value::<StartAttemptId>(id.clone()).unwrap()),
        cause: Some(cause),
        discard_change: None,
    })
}

// ---- G1. Order ----

#[tokio::test]
async fn g1_authority_frames_are_lifecycle_facts_in_strictly_increasing_seq() {
    let (engine, _, server) = setup();
    let (mut observer, snapshot) = observe(&server).await;
    assert_view(&snapshot, "idle", None, true);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    // A heartbeat is telemetry, not a lifecycle fact; it never reaches authority.
    engine.bus.get().unwrap().publish(
        Event::status(StreamState::Streaming, true, None)
            .with_attempt(Some(serde_json::from_value(id.clone()).unwrap())),
    );
    let stop = operator
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(stop["result"]["outcome"], "released", "{stop}");

    let frames = statuses(&engine, &mut observer).await;
    let mut last = snapshot["seq"].as_u64().unwrap();
    let mut states = Vec::new();
    for frame in &frames {
        assert!(
            frame.get("vacant").is_some(),
            "not a lifecycle frame: {frame}"
        );
        let seq = frame["seq"].as_u64().unwrap();
        assert!(seq > last, "seq must strictly increase: {frames:?}");
        last = seq;
        if states.last() != Some(&frame["state"]) {
            states.push(frame["state"].clone());
        }
    }
    assert_eq!(
        states,
        [
            json!("starting"),
            json!("streaming"),
            json!("stopping"),
            json!("idle")
        ],
        "{frames:?}"
    );
    let idle = frames.last().unwrap();
    assert_view(idle, "idle", None, true);
    assert_end(idle, &id, "released", "operator");
}

#[tokio::test]
async fn g1_an_idle_reload_publishes_its_vacancy_frames() {
    let (engine, _, server) = setup();
    let (entered, resume) = idle_backend_reload::hold_monitor(&engine);
    let (mut observer, _) = observe(&server).await;
    let mut reload = Peer::connect(&server).await;
    reload
        .send("reload-config", json!({"audio":{"backend":"alsa"}}))
        .await;
    timeout(Duration::from_secs(3), entered)
        .await
        .unwrap()
        .unwrap();
    let held = until(&mut observer, |frame| frame["vacant"] == false).await;
    assert_view(&held, "idle", None, false);
    resume.send(()).unwrap();
    assert_eq!(reload.next().await["result"]["applies"], "next-session");
    let free = until(&mut observer, |frame| frame["vacant"] == true).await;
    assert_view(&free, "idle", None, true);
    assert!(statuses(&engine, &mut observer).await.is_empty());
}

// ---- G2. Ends survive lag ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g2_a_lagged_authority_subscriber_gets_a_fresh_snapshot_that_keeps_the_end() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let stop = operator
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(stop["result"]["outcome"], "released", "{stop}");
    let (mut observer, snapshot) = observe(&server).await;
    assert_end(&snapshot, &id, "released", "operator");

    // Not reading while lifecycle frames overflow the socket and the bus ring
    // forces the server's receiver to lag.
    engine.flood_lifecycle_for_test(20_000);
    let fresh = loop {
        let frame = observer.next().await["params"].clone();
        if frame["snapshot"] == true {
            break frame;
        }
    };
    assert_view(&fresh, "idle", None, true);
    assert_end(&fresh, &id, "released", "operator");
    let resync_seq = fresh["seq"].as_u64().unwrap();

    // A later field-only frame keeps the end; a new identity clears it.
    let (entered, resume) = idle_backend_reload::hold_monitor(&engine);
    let mut reload = Peer::connect(&server).await;
    reload
        .send("reload-config", json!({"audio":{"backend":"alsa"}}))
        .await;
    timeout(Duration::from_secs(3), entered)
        .await
        .unwrap()
        .unwrap();
    let held = until(&mut observer, |frame| frame["vacant"] == false).await;
    assert!(held["seq"].as_u64().unwrap() > resync_seq, "{held}");
    assert_end(&held, &id, "released", "operator");
    resume.send(()).unwrap();
    assert_eq!(reload.next().await["result"]["applies"], "next-session");
    let free = until(&mut observer, |frame| frame["vacant"] == true).await;
    assert_end(&free, &id, "released", "operator");

    let successor = start_scoped(&mut operator).await;
    let starting = until(&mut observer, |frame| frame["state"] == "starting").await;
    assert_eq!(starting["stream_id"], successor, "{starting}");
    assert_eq!(starting.get("last_end"), None, "{starting}");
}

// ---- G3. Compatibility ----

#[tokio::test]
async fn g3_older_clients_receive_todays_frames_and_replies() {
    let (engine, _, server) = setup();
    let mut legacy = Peer::connect(&server).await;
    subscribe(&mut legacy, json!({"topics":AUTHORITY})).await;
    let mut hydrated = Peer::connect(&server).await;
    subscribe(&mut hydrated, json!({"topics":AUTHORITY,"snapshot":true})).await;
    assert_status(&hydrated.next().await["params"], "idle", None, true);
    let (mut authority, _) = observe(&server).await;

    // An idle reload changes only authority facts: older clients see no frame.
    let (entered, resume) = idle_backend_reload::hold_monitor(&engine);
    let mut reload = Peer::connect(&server).await;
    reload
        .send("reload-config", json!({"audio":{"backend":"alsa"}}))
        .await;
    timeout(Duration::from_secs(3), entered)
        .await
        .unwrap()
        .unwrap();
    resume.send(()).unwrap();
    let reply = reload.next().await;
    assert_eq!(reply["result"]["applies"], "next-session", "{reply}");
    assert_eq!(reply["result"].get("live"), None, "{reply}");
    for peer in [&mut legacy, &mut hydrated] {
        assert!(statuses(&engine, peer).await.is_empty());
    }
    let vacancy = statuses(&engine, &mut authority).await;
    assert_eq!(
        vacancy
            .iter()
            .map(|f| f["vacant"].clone())
            .collect::<Vec<_>>(),
        [json!(false), json!(true)],
        "{vacancy:?}"
    );

    // Start and an untargeted Stop: today's states, in today's order, today's reply.
    let mut operator = Peer::connect(&server).await;
    start_legacy(&server, &mut operator).await;
    let stop = operator.call("stop", Value::Null).await;
    assert_eq!(stop["result"], json!({"state":"idle"}), "{stop}");
    for peer in [&mut legacy, &mut hydrated] {
        let frames = statuses(&engine, peer).await;
        let states: Vec<_> = frames.iter().map(|f| f["state"].clone()).collect();
        assert_eq!(
            states,
            [
                json!("starting"),
                json!("streaming"),
                json!("stopping"),
                json!("idle")
            ],
            "{frames:?}"
        );
        assert!(frames
            .windows(2)
            .all(|pair| pair[0]["seq"].as_u64() < pair[1]["seq"].as_u64()));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g3_a_snapshot_subscriber_sees_todays_capture_transition() {
    let (engine, server, gate) = gated_setup(2, &[]);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let mut hydrated = Peer::connect(&server).await;
    subscribe(&mut hydrated, json!({"topics":AUTHORITY,"snapshot":true})).await;
    assert_status(
        &hydrated.next().await["params"],
        "streaming",
        Some(&id),
        true,
    );
    request_transition(&engine, TransitionKind::Suspend);
    entered(&gate).await;
    let frame = hydrated.next().await["params"].clone();
    assert_status(&frame, "streaming", Some(&id), false);
    assert_eq!(
        frame["active_encode"]["capture"]["transition"]["kind"],
        "suspend"
    );
    let extra = statuses(&engine, &mut hydrated).await;
    assert!(
        extra.is_empty(),
        "unexpected frames before rebuild: {extra:?}"
    );
    gate.release.send(()).unwrap();
    let rebuilt = hydrated.next().await["params"].clone();
    assert_status(&rebuilt, "streaming", Some(&id), false);
    assert_eq!(
        rebuilt["active_encode"]["capture"]["transition"],
        Value::Null
    );
    let stop = operator.call("stop", Value::Null).await;
    assert_eq!(stop["result"], json!({"state":"idle"}), "{stop}");
}

// ---- G4. Non-match is inert ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g4_a_stop_for_another_stream_changes_nothing_mid_transition() {
    let (engine, server, gate) = gated_setup(3, &[]);
    let mut operator = Peer::connect(&server).await;
    let ended = start_scoped(&mut operator).await;
    assert_eq!(
        operator.call("stop", Value::Null).await["result"]["state"],
        "idle"
    );
    let live = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    request_transition(&engine, TransitionKind::Suspend);
    entered(&gate).await;

    let fence = view(&server).await["seq"].clone();
    for target in [json!(NEVER_SEEN), ended.clone()] {
        let reply = operator
            .call("stop", json!({"attempt_id": target, "cause": "operator"}))
            .await;
        assert_eq!(reply["result"]["outcome"], "not_target", "{reply}");
        assert_eq!(reply["result"]["attempt_id"], target, "{reply}");
    }
    assert_eq!(
        view(&server).await["seq"],
        fence,
        "a non-matching Stop published a frame"
    );

    gate.release.send(()).unwrap();
    let rebuilt = until(&mut observer, |frame| frame["session_seq"].is_u64()).await;
    assert_view(&rebuilt, "streaming", Some(&live), false);
    assert_eq!(
        serde_json::to_value(engine.inner.lock().attempt_id()).unwrap(),
        live
    );
    let stop = operator
        .call("stop", json!({"attempt_id": live, "cause": "operator"}))
        .await;
    assert_eq!(stop["result"]["outcome"], "released", "{stop}");
}

// ---- G5. Match ----

#[tokio::test]
async fn g5_a_live_target_is_stopped_and_its_end_recorded() {
    let (_, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    let stop = operator
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(
        stop["result"],
        json!({"state":"idle","attempt_id":id,"outcome":"released"}),
        "{stop}"
    );
    let idle = until(&mut observer, |frame| frame["state"] == "idle").await;
    assert_view(&idle, "idle", None, true);
    assert_end(&idle, &id, "released", "operator");
}

#[tokio::test]
async fn g5_a_reservation_is_removed_and_reported_not_started() {
    let (_, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = operator.prepare().await;
    let stop = operator
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(stop["result"]["outcome"], "not_started", "{stop}");
    let start = operator.call("start", start_with(&id)).await;
    assert_eq!(
        start["error"]["data"]["code"], "cerastream.state.not_owner",
        "the reservation was removed: {start}"
    );
    assert_view(&view(&server).await, "idle", None, true);
}

#[tokio::test]
async fn g5_an_uncommitted_start_is_cancelled_by_its_targeted_stop() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let mut stopper = Peer::connect(&server).await;
    let id = operator.prepare().await;
    let (resume, held) = oneshot::channel();
    let (entered, observed) = oneshot::channel();
    *engine.start_commit_barrier.lock() = Some((entered, held));
    operator.send("start", start_with(&id)).await;
    timeout(Duration::from_secs(5), observed)
        .await
        .unwrap()
        .unwrap();
    assert_view(&view(&server).await, "starting", Some(&id), false);
    let (mut observer, _) = observe(&server).await;
    stopper
        .send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    // Resume the commit only once the Stop has claimed the attempt.
    until(&mut observer, |frame| frame["stop_cause"] == "operator").await;
    resume.send(()).unwrap();
    let start = operator.next().await;
    assert_eq!(
        start["error"]["data"]["code"], "cerastream.state.start_cancelled",
        "{start}"
    );
    let stop = stopper.next().await;
    assert_eq!(stop["result"]["outcome"], "released", "{stop}");
    let idle = view(&server).await;
    assert_view(&idle, "idle", None, true);
    assert_end(&idle, &id, "released", "operator");
    assert_eq!(idle["last_end"]["live_ms"], 0, "it never went live: {idle}");
}

#[tokio::test]
async fn g5_a_retained_target_settles_through_its_slot() {
    let pending = after_transition::change_config_timeout(false).await;
    let PendingStop {
        engine,
        server,
        mut operator,
        id,
        release,
        ..
    } = pending;
    let retained = view(&server).await;
    assert_view(&retained, "idle", Some(&id), false);
    let (mut observer, _) = observe(&server).await;
    let stop = operator
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(stop["result"]["outcome"], "retiring", "{stop}");
    release.send(()).unwrap();
    let idle = until_reaping(&engine, &mut observer, |frame| frame["vacant"] == true).await;
    assert_view(&idle, "idle", None, true);
    assert_end(&idle, &id, "released", "operator");
}

#[tokio::test]
async fn g5_a_quarantined_target_reports_quarantine_and_keeps_the_fence() {
    let mut pending = PendingStop::hold(true).await;
    pending.engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 0,
        ..ChangeDeadlines::PRODUCTION
    });
    let id = pending.id.clone();
    let first = pending
        .operator
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(first["result"]["outcome"], "retiring", "{first}");
    let (mut observer, _) = observe(&pending.server).await;
    pending.release.send(()).unwrap();
    let quarantined = until_reaping(&pending.engine, &mut observer, |frame| {
        frame["last_end"]["outcome"] == "quarantined"
    })
    .await;
    assert_view(&quarantined, "stopping", Some(&id), false);
    assert_end(&quarantined, &id, "quarantined", "operator");
    let again = pending
        .operator
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(again["result"]["outcome"], "quarantined", "{again}");
    assert_start_fenced(&mut pending.operator).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g5_a_duplicate_is_inert_during_and_after_the_first_stop() {
    let mut pending = PendingStop::hold(false).await;
    pending.engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 30_000,
        ..ChangeDeadlines::PRODUCTION
    });
    let id = pending.id.clone();
    let mut duplicate = Peer::connect(&pending.server).await;
    let (mut observer, _) = observe(&pending.server).await;
    pending
        .operator
        .send("stop", json!({"attempt_id": id, "cause": "reconfigure"}))
        .await;
    until(&mut observer, |frame| frame["state"] == "stopping").await;
    let during = duplicate
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(during["result"]["outcome"], "retiring", "{during}");
    assert!(
        statuses(&pending.engine, &mut observer).await.is_empty(),
        "a duplicate has no effect"
    );
    pending.release.send(()).unwrap();
    let first = pending.operator.next().await;
    assert_eq!(first["result"]["outcome"], "released", "{first}");
    let idle = view(&pending.server).await;
    assert_end(&idle, &id, "released", "reconfigure");
    let after = duplicate
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(after["result"]["outcome"], "not_target", "{after}");
    assert_end(&view(&pending.server).await, &id, "released", "reconfigure");
}

#[tokio::test]
async fn g5_a_legacy_identity_is_stopped_by_its_id() {
    let (_, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut operator).await;
    assert_view(&view(&server).await, "streaming", Some(&id), false);
    let stop = operator
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(
        stop["result"],
        json!({"state":"idle","attempt_id":id,"outcome":"released"}),
        "{stop}"
    );
    let idle = view(&server).await;
    assert_view(&idle, "idle", None, true);
    assert_end(&idle, &id, "released", "operator");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g5_a_stream_mid_transition_is_stopped_by_its_id() {
    let (engine, server, gate) = gated_setup(2, &[]);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    request_transition(&engine, TransitionKind::Suspend);
    entered(&gate).await;
    operator
        .send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    let stop = timeout(Duration::from_secs(10), async {
        until(&mut observer, |frame| frame["stop_cause"] == "operator").await;
        gate.release.send(()).unwrap();
        operator.next_with_timeout(Duration::from_secs(10)).await
    })
    .await
    .expect("the Stop matches before the transition is released and then settles");
    assert_eq!(stop["result"]["outcome"], "released", "{stop}");
    let idle = view(&server).await;
    assert_view(&idle, "idle", None, true);
    assert_end(&idle, &id, "released", "operator");
}

/// A matched retained legacy Stop re-checks its slot after the lifecycle lock: if
/// that slot released meanwhile, it waits on no other owner's slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g5_a_retained_legacy_stop_settles_only_its_own_slot() {
    let (engine, server, _operator, id, _observer, release) =
        retained_by_transition(true, false).await;
    engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 30_000,
        ..ChangeDeadlines::PRODUCTION
    });
    let lifecycle = engine.lifecycle.lock().await;
    let mut stop = Box::pin(engine.stop_impl(targeted(&id, StopCause::Operator)));
    assert!(
        timeout(Duration::ZERO, &mut stop).await.is_err(),
        "the Stop matched and now waits for the lifecycle lock"
    );
    // Its slot releases while it waits, reaped by the lifecycle holder's own
    // teardown wait; then another owner holds the fence.
    release.send(()).unwrap();
    timeout(Duration::from_secs(5), engine.await_session_retirement())
        .await
        .expect("the matched slot released");
    assert_end(&view(&server).await, &id, "released", "operator");
    let (commit, committed) = oneshot::channel::<()>();
    let backend = engine.cfg.lock().audio.backend;
    let _unrelated = engine.install_idle_audio_reload(backend, async move {
        let _ = committed.await;
    });
    drop(lifecycle);
    let stopped = timeout(Duration::from_secs(5), stop)
        .await
        .expect("the Stop settles no slot but its own")
        .unwrap();
    assert_eq!(stopped.outcome, Some(TargetedStopOutcome::Released));
    assert!(
        engine
            .inner
            .lock()
            .retiring
            .as_ref()
            .is_some_and(|slot| slot.has_idle_reload()),
        "the unrelated slot is untouched"
    );
    commit.send(()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g5_a_duplicate_for_a_quarantined_legacy_slot_reports_quarantined() {
    let (engine, _server, mut operator, id, mut observer, release) =
        retained_by_transition(true, true).await;
    release.send(()).unwrap();
    until_reaping(&engine, &mut observer, |frame| {
        frame["last_end"]["outcome"] == "quarantined"
    })
    .await;
    for stop in ["first", "duplicate"] {
        let reply = operator
            .call("stop", json!({"attempt_id": id, "cause": "operator"}))
            .await;
        assert_eq!(reply["result"]["outcome"], "quarantined", "{stop}: {reply}");
    }
}

// ---- G7. Cause ----

/// An untargeted Stop that waited for the lifecycle lock records `client` on the
/// stream it then stops, even one that claimed the engine while it waited.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g7_an_untargeted_stop_that_waited_records_client_on_the_stream_it_stops() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = operator.prepare().await;
    let (entered, validating) = oneshot::channel();
    let (resume, held) = oneshot::channel();
    *engine.start_validation_barrier.lock() = Some((entered, held));
    operator.send("start", start_with(&id)).await;
    timeout(Duration::from_secs(5), validating)
        .await
        .unwrap()
        .unwrap();
    // Nothing owns the engine yet: the Stop's first section names no stream, then
    // it waits for the lifecycle lock the Start holds.
    let mut stop = Box::pin(engine.stop_impl(None));
    assert!(timeout(Duration::ZERO, &mut stop).await.is_err());
    resume.send(()).unwrap();
    assert_eq!(operator.next().await["result"]["attempt_id"], id);
    assert_eq!(stop.await.unwrap().state, StreamState::Idle);
    assert_end(&view(&server).await, &id, "released", "client");
}

/// A Stop after an end nobody asked for cannot rewrite its cause: the recorded
/// cause is frozen with the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g7_a_stop_after_an_unsolicited_quarantine_keeps_the_recorded_cause() {
    let (engine, server, mut operator, id, mut observer, release) =
        retained_by_transition(false, true).await;
    release.send(()).unwrap();
    until_reaping(&engine, &mut observer, |frame| {
        frame["last_end"]["outcome"] == "quarantined"
    })
    .await;
    let stop = operator
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(stop["result"]["outcome"], "quarantined", "{stop}");
    let after = view(&server).await;
    assert_end(&after, &id, "quarantined", "engine");
    assert_eq!(after["stop_cause"], "engine", "{after}");
}

#[tokio::test]
async fn g7_an_untargeted_stop_records_client() {
    let (_, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    assert_eq!(
        operator.call("stop", Value::Null).await["result"],
        json!({"state":"idle"})
    );
    assert_end(&view(&server).await, &id, "released", "client");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g7_an_end_nobody_asked_for_records_engine() {
    // The rebuild and its safe harbor both fail: a terminal end with no Stop.
    let (engine, server, _gate) = gated_setup(0, &[2, 3]);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    request_transition(&engine, TransitionKind::Suspend);
    let idle = until_reaping(&engine, &mut observer, |frame| frame["vacant"] == true).await;
    assert_end(&idle, &id, "released", "engine");
}

// ---- G8. Legacy identity ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g8_a_legacy_identity_survives_a_change_config_rebuild() {
    let (engine, server, gate) = gated_setup(2, &[]);
    let mut operator = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut operator).await;
    let (mut observer, _) = observe(&server).await;
    operator
        .send("change-config", json!({"resolution":"1280x720"}))
        .await;
    entered(&gate).await;
    let window = view(&server).await;
    assert_eq!(window["stream_id"], id, "{window}");
    assert_eq!(window["vacant"], false, "G9: vacant stays false: {window}");
    gate.release.send(()).unwrap();
    let change = operator.next_with_timeout(Duration::from_secs(10)).await;
    assert_eq!(change["result"]["phase"], "applied", "{change}");
    for frame in statuses(&engine, &mut observer).await {
        assert_eq!(frame["stream_id"], id, "{frame}");
        assert_eq!(frame["vacant"], false, "{frame}");
    }
    assert_view(&view(&server).await, "streaming", Some(&id), false);
}

#[tokio::test]
async fn g8_a_failed_legacy_start_clears_its_identity_with_a_vacant_frame() {
    let (engine, server, _gate) = gated_setup(0, &[1]);
    let (mut observer, _) = observe(&server).await;
    let mut operator = Peer::connect(&server).await;
    let start = operator
        .call("start", serde_json::to_value(race_start_params()).unwrap())
        .await;
    assert!(start.get("error").is_some(), "{start}");
    let starting = until(&mut observer, |frame| frame["state"] == "starting").await;
    let id = starting["stream_id"].clone();
    assert!(id.is_string(), "{starting}");
    assert_eq!(starting["vacant"], false, "{starting}");
    let idle = until(&mut observer, |frame| frame["vacant"] == true).await;
    assert_view(&idle, "idle", None, true);
    assert_end(&idle, &id, "released", "engine");
    assert_eq!(idle["last_end"]["live_ms"], 0, "{idle}");
    assert!(statuses(&engine, &mut observer).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g8_a_failed_rebuild_keeps_the_identity_and_a_terminal_one_clears_it() {
    // Build 2 (the rebuild) fails and its safe harbor (build 3) succeeds.
    let (engine, server, _gate) = gated_setup(0, &[2, 4, 5]);
    let mut operator = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut operator).await;
    let (mut observer, _) = observe(&server).await;
    request_transition(&engine, TransitionKind::Suspend);
    let harbor = until(&mut observer, |frame| frame["session_seq"].is_u64()).await;
    assert_view(&harbor, "streaming", Some(&id), false);
    until(&mut observer, |frame| {
        frame["capture_transition_active"] == false
    })
    .await;

    // Builds 4 and 5 fail: the terminal path clears it.
    request_transition(&engine, TransitionKind::Suspend);
    let idle = until_reaping(&engine, &mut observer, |frame| frame["vacant"] == true).await;
    assert_view(&idle, "idle", None, true);
    assert_end(&idle, &id, "released", "engine");
}

// ---- G9. Vacancy (change-config window; the idle reload is G1) ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g9_vacancy_stays_false_through_a_scoped_change_config() {
    let (engine, server, gate) = gated_setup(2, &[]);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    operator
        .send("change-config", json!({"resolution":"1280x720"}))
        .await;
    entered(&gate).await;
    let window = view(&server).await;
    assert_eq!(window["vacant"], false, "{window}");
    assert_eq!(window["stream_id"], id, "{window}");
    gate.release.send(()).unwrap();
    let change = operator.next_with_timeout(Duration::from_secs(10)).await;
    assert_eq!(change["result"]["phase"], "applied", "{change}");
    for frame in statuses(&engine, &mut observer).await {
        assert_eq!(frame["vacant"], false, "{frame}");
    }
}
