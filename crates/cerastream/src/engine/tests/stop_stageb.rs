//! Stage B of the Stop rebuild through the real IPC server: the Apply verdict,
//! its acceptance hook, the layout seam and their terminals (r18 B7.1).
//!
//! Order comes only from held seams; `BOUND` only limits a wait, and every
//! held seam is released before its observation is asserted.

use cerastream_core::graph::ElementSpec;
use cerastream_ipc::config_change::{CHANGE_RECEIPT_DUPLICATE, CHANGE_RECEIPT_KEY_REQUIRED};
use cerastream_ipc::messages::{CompositionConfig, CompositionLayout};
use gstreamer as gst;

use super::*;
use crate::engine::authority::CutIn;
use crate::engine::composition::{
    CompositionProperty, CompositionSession, ReadyGate, INSTALLED_HELD, READY_TRIAL_HELD,
    READY_TRIAL_SPEC, RELINK_REFUSED, WRITE_HELD, WRITE_REFUSED,
};
use crate::engine::config_change::{CHANGE_PANIC, CLAIM_HELD};
use crate::engine::start_attempt::LegacyStream;
use crate::engine::stop_ledger::{receipt::CAPACITY, verdict::Terminal};

const BOUND: Duration = Duration::from_secs(10);

#[path = "stop_stageb/legacy_swap_stop.rs"]
mod legacy_swap_stop;

/// A committed legacy stream whose live session composes two registered
/// cameras through a compositor that records its writes.
struct LiveLayout {
    engine: Arc<Engine>,
    server: Server,
    stream: Value,
    element: gst::Element,
    writes: Arc<parking_lot::Mutex<Vec<CompositionProperty>>>,
    current: CompositionConfig,
    next: CompositionConfig,
}

impl LiveLayout {
    fn new(teardown_ms: u64) -> Self {
        use cerastream_core::sources::{DeviceRegistry, DiscoveredDevice, NullSink};

        gst::init().unwrap();
        let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Rk3588));
        engine.set_change_deadlines(ChangeDeadlines {
            teardown_ms,
            ..ChangeDeadlines::PRODUCTION
        });
        let server = Server::new(engine.clone());
        let primary = DiscoveredDevice::video("primary", "/dev/video0");
        let secondary = DiscoveredDevice::video("secondary", "/dev/video1");
        let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
        let now = std::time::Instant::now();
        for camera in [&primary, &secondary] {
            registry.observe_added(camera.clone(), now);
        }
        registry.flush(now);
        *engine.device_registry_guard() = registry;
        let current: CompositionConfig = serde_json::from_value(
            json!({"secondary_input_id":secondary.id,"layout":"pip-top-right"}),
        )
        .unwrap();
        let next: CompositionConfig = serde_json::from_value(
            json!({"secondary_input_id":secondary.id,"layout":"pbp-left-right"}),
        )
        .unwrap();
        let mut params = race_start_params();
        params.pipeline = "auto".into();
        params.input_id = Some(primary.id.clone());
        params.composition = Some(current.clone());
        let element = gst::ElementFactory::make("identity").build().unwrap();
        let writes = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mut session = Session::fake(Arc::new(BuildTransport { fail: false }));
        session.mode = crate::engine::SessionMode::Composition;
        session.switch = None;
        session.composition = Some(CompositionSession::fake(
            element.clone(),
            primary.id,
            current.clone(),
            Arc::clone(&writes),
        ));
        let mut owner = LegacyStream::new().unwrap();
        owner.mark_committed();
        let stream = json!(owner.id);
        {
            let mut inner = engine.inner.lock();
            inner.state = StreamState::Streaming;
            inner.legacy_stream = Some(owner);
            inner.session = Some(session);
            inner.current_params = Some(params);
            engine.publish_lifecycle(&inner, Event::status(StreamState::Streaming, false, None));
        }
        Self {
            engine,
            server,
            stream,
            element,
            writes,
            current,
            next,
        }
    }

    fn playing_program(&self) -> gst::Pipeline {
        use crate::engine::launch_watch;

        let pipeline = launch_watch::pipeline();
        {
            let mut inner = self.engine.inner.lock();
            let session = inner.session.as_mut().unwrap();
            session.pipeline = pipeline.clone();
            session.picture.graph = launch_watch::watch(&pipeline).unwrap();
            session.liveness = Arc::new(FrameLiveness::new(u64::MAX, 0));
            session.liveness.record(0);
        }
        pipeline.set_state(gst::State::Playing).unwrap();
        pipeline
    }

    fn change(&self, attempt: &str, config: &CompositionConfig) -> Value {
        json!({"stream_id":self.stream,"attempt_id":attempt,"composition":config})
    }

    fn wrote(&self, config: &CompositionConfig) -> bool {
        self.writes
            .lock()
            .contains(&CompositionProperty::Layout(config.layout))
    }
}

/// A subscriber to lifecycle and `config-change` frames, past its snapshot.
async fn watch(server: &Server) -> Peer {
    let mut peer = Peer::connect(server).await;
    subscribe(
        &mut peer,
        json!({"topics":["status","config-change"],"snapshot":true,"authority":true}),
    )
    .await;
    let snapshot = peer.next().await;
    assert_eq!(snapshot["params"]["snapshot"], true, "{snapshot}");
    peer
}

/// Every frame up to and including the first that matches, while driving the
/// retirement reaper the run loop would drive.
async fn frames_until(
    engine: &Engine,
    peer: &mut Peer,
    matches: impl Fn(&Value) -> bool,
) -> Vec<Value> {
    let collect = async {
        let mut frames = Vec::new();
        loop {
            let frame = peer.next().await["params"].clone();
            let done = matches(&frame);
            frames.push(frame);
            if done {
                return frames;
            }
        }
    };
    tokio::pin!(collect);
    let mut tick = tokio::time::interval(Duration::from_millis(2));
    timeout(BOUND, async {
        loop {
            tokio::select! {
                frames = &mut collect => return frames,
                _ = tick.tick() => engine.session_retirement_tick(),
            }
        }
    })
    .await
    .expect("the expected frame never arrived")
}

fn vacant(frame: &Value) -> bool {
    frame["type"] == "status" && frame["vacant"] == true
}

/// The `config-change` terminals published for `attempt`, in order.
fn terminals<'a>(frames: &'a [Value], attempt: &str) -> Vec<&'a Value> {
    frames
        .iter()
        .filter(|frame| {
            frame["type"] == "config-change"
                && frame["attempt_id"] == attempt
                && frame["phase"] != "applying"
        })
        .collect()
}

fn hold_next_write(element: &gst::Element) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (entered, at) = oneshot::channel();
    let (resume, wait) = mpsc::channel();
    WRITE_HELD.lock().push((element.clone(), (entered, wait)));
    (at, resume)
}

fn assert_terminal(frame: &Value, phase: &str, reason: Option<&str>) {
    assert_eq!(frame["phase"], phase, "{frame}");
    assert_eq!(frame["reason"].as_str(), reason, "{frame}");
}

/// What a client Stop accepted while the first forward layout setter is held
/// observed before the setter was resumed, then the Apply's reply.
async fn a_stop_during_a_held_setter() -> (LiveLayout, Peer, Option<(Value, Value, Value)>, Value) {
    let live = LiveLayout::new(50);
    let observer = watch(&live.server).await;
    let mut apply = Peer::connect(&live.server).await;
    let mut stop = Peer::connect(&live.server).await;
    let mut changes = Peer::connect(&live.server).await;
    subscribe(&mut changes, json!({"topics":["config-change"]})).await;
    let (at_write, resume) = hold_next_write(&live.element);
    apply
        .send("change-config", live.change("layout", &live.next))
        .await;
    timeout(BOUND, at_write)
        .await
        .expect("the forward setter was never reached")
        .unwrap();
    stop.send("stop", json!({"attempt_id":live.stream,"cause":"client"}))
        .await;
    // The bound runs on its own thread, so a change that pins the engine's
    // workers cannot stall it; it always lets the setter go.
    let (observed, watched) = mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        let in_time = watched.recv_timeout(BOUND).is_ok();
        let _ = resume.send(());
        in_time
    });
    let frames = timeout(3 * BOUND, async {
        let applying = changes.next_with_timeout(3 * BOUND).await["params"].clone();
        let terminal = changes.next_with_timeout(3 * BOUND).await["params"].clone();
        (applying, terminal, stop.next_with_timeout(3 * BOUND).await)
    })
    .await
    .ok();
    let _ = observed.send(());
    let in_time = watchdog.join().expect("the watchdog thread");
    let held = frames.filter(|_| in_time);
    let applied = timeout(BOUND, apply.next())
        .await
        .expect("the Apply never replied");
    (live, observer, held, applied)
}

/// B-P3: the forward layout setter runs outside `inner`. A Stop accepted while
/// it is held decides the change, announces its terminal and replies, all
/// before the setter returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_held_layout_setter_never_holds_a_stop_out() {
    let (_live, _observer, held, _) = a_stop_during_a_held_setter().await;
    let (applying, terminal, reply) = held.expect("the Stop waited for the held layout setter");
    assert_eq!(applying["phase"], "applying", "{applying}");
    assert_eq!(terminal["attempt_id"], "layout", "{terminal}");
    assert_terminal(&terminal, "rollback_failed", Some("stopped"));
    assert_eq!(reply["result"]["outcome"], "retiring", "{reply}");
}

/// B-P4: a Stop that wins before the install writes nothing more: no undo, no
/// install, and the Apply and the Stop each end with their own outcome.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_stop_before_the_install_writes_nothing_more() {
    let (live, mut observer, held, applied) = a_stop_during_a_held_setter().await;
    assert!(held.is_some(), "the Stop waited for the held layout setter");
    assert_eq!(
        (&applied["result"]["phase"], &applied["result"]["reason"]),
        (&json!("rollback_failed"), &json!("stopped")),
        "the losing change did not end stopped: {applied}"
    );
    assert!(
        live.wrote(&live.next),
        "the admitted forward write never ran"
    );
    assert!(
        !live.wrote(&live.current),
        "the losing change undid its layout: {:?}",
        live.writes.lock()
    );
    let end = frames_until(&live.engine, &mut observer, vacant).await;
    assert_end(end.last().unwrap(), &live.stream, "released", "client");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_live_layout_publishes_the_program_right_after_applied() {
    let live = LiveLayout::new(2_000);
    let mut apply = Peer::connect(&live.server).await;
    let pipeline = live.playing_program();
    let mut events = live.engine.bus.get().unwrap().subscribe();
    let reply = apply
        .call("change-config", live.change("layout", &live.next))
        .await;
    pipeline.set_state(gst::State::Null).unwrap();
    assert_terminal(&reply["result"], "applied", None);
    let frames: Vec<_> = (0..events.len())
        .map(|_| json!(events.try_recv().unwrap().params))
        .collect();
    let ends = terminals(&frames, "layout");
    assert_eq!(ends.len(), 1, "{frames:?}");
    assert_terminal(ends[0], "applied", None);
    let [.., result, status] = frames.as_slice() else {
        panic!("{frames:?}")
    };
    assert_eq!(result, ends[0], "{frames:?}");
    assert_eq!(status["type"], "status");
    assert_eq!(status["state"], "streaming");
    assert!(status.get("attempt_id").is_none());
    assert_eq!(status["active_encode"]["resolution"], "640x480");
    assert_eq!(status["active_encode"]["pipeline_playing"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_program_eos_after_layout_install_keeps_applied_without_a_refresh() {
    use crate::engine::bus_loop;
    use crate::engine::capture_rebind::bus_error::CaptureErrorRouter;

    let live = LiveLayout::new(2_000);
    let mut apply = Peer::connect(&live.server).await;
    let pipeline = live.playing_program();
    let bus = live.engine.bus.get().unwrap().clone();
    let mut events = bus.subscribe();
    let (entered, installed) = oneshot::channel();
    let (resume, wait) = mpsc::channel();
    INSTALLED_HELD
        .lock()
        .push((live.element.clone(), (entered, wait)));
    apply
        .send("change-config", live.change("layout", &live.next))
        .await;
    timeout(BOUND, installed).await.unwrap().unwrap();

    // Post through Program, not directly to its bus: EOS ends this exact graph
    // while its cached state and last send still look healthy.
    let native = pipeline.bus().unwrap();
    let router = CaptureErrorRouter::new(Arc::clone(&live.engine.inner), native.clone());
    pipeline
        .post_message(gst::message::Eos::builder().src(&pipeline).build())
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    let worker = tokio::task::spawn_blocking(move || {
        bus_loop(
            native,
            Some(bus),
            StreamingLevelTap::default(),
            router,
            worker_stop,
        );
    });
    let before = timeout(BOUND, async {
        let mut frames = Vec::new();
        loop {
            let event = events.recv().await.unwrap();
            frames.push(json!(event.params));
            if matches!(
                event.params,
                Event::Status {
                    state: StreamState::Idle,
                    ..
                }
            ) {
                return frames;
            }
        }
    })
    .await;
    stop.store(true, Ordering::Release);
    resume.send(()).unwrap();
    let reply = apply.next_with_timeout(BOUND).await;
    worker.await.unwrap();
    pipeline.set_state(gst::State::Null).unwrap();
    let mut frames = before.expect("the bus worker published Idle before the layout resumed");
    while !events.is_empty() {
        frames.push(json!(events.try_recv().unwrap().params));
    }
    assert_terminal(&reply["result"], "applied", None);
    let [applying, idle, applied] = frames.as_slice() else {
        panic!("{frames:?}")
    };
    assert_eq!(applying["phase"], "applying");
    assert_eq!(idle["state"], "idle");
    assert_eq!(applied["attempt_id"], "layout");
    assert_terminal(applied, "applied", None);
}

/// B-P5: an Apply installed before the Stop stays applied, and the Stop's
/// acceptance announces the installed terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_an_installed_layout_outlives_a_later_stop() {
    let live = LiveLayout::new(50);
    let mut observer = watch(&live.server).await;
    let mut apply = Peer::connect(&live.server).await;
    let mut stop = Peer::connect(&live.server).await;
    let mut changes = Peer::connect(&live.server).await;
    subscribe(&mut changes, json!({"topics":["config-change"]})).await;
    let mut ordinary = live.engine.bus.get().unwrap().subscribe();
    let (entered, at_install) = oneshot::channel();
    let (resume, wait) = mpsc::channel();
    INSTALLED_HELD
        .lock()
        .push((live.element.clone(), (entered, wait)));
    apply
        .send("change-config", live.change("layout", &live.next))
        .await;
    timeout(BOUND, at_install)
        .await
        .expect("the install was never reached")
        .unwrap();
    stop.send("stop", json!({"attempt_id":live.stream,"cause":"operator"}))
        .await;
    let announced = timeout(BOUND, async {
        changes.next().await;
        changes.next().await["params"].clone()
    })
    .await;
    resume.send(()).unwrap();
    let applied = timeout(BOUND, apply.next())
        .await
        .expect("the Apply never replied");
    let announced = announced.expect("the acceptance announced nothing");
    assert_eq!(
        announced["phase"], "applied",
        "the acceptance rewrote an installed change: {announced}"
    );
    assert_eq!(announced["reason"], Value::Null, "{announced}");
    assert_eq!(applied["result"]["phase"], "applied", "{applied}");
    assert_eq!(applied["result"]["state"], "streaming", "{applied}");
    assert!(live.wrote(&live.next) && !live.wrote(&live.current));
    let end = frames_until(&live.engine, &mut observer, vacant).await;
    assert_end(end.last().unwrap(), &live.stream, "released", "operator");
    let frames: Vec<_> = (0..ordinary.len())
        .map(|_| json!(ordinary.try_recv().unwrap().params))
        .collect();
    let applied = frames.iter().position(|f| f["phase"] == "applied").unwrap();
    assert!(
        !frames[applied + 1..]
            .iter()
            .any(|f| f["state"] == "streaming"),
        "{frames:?}"
    );
}

/// The watchdog's lifecycle-holder rule through a real change. Held right after
/// its claim, before it takes the lifecycle lock, nothing counts; once it holds
/// the lock the ping stays inside twice the published bound and is withheld past
/// it; releasing the lock ends the rule. Media is healthy at every probe, so only
/// the rule decides.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_only_a_change_holding_its_lock_past_twice_its_bound_withholds_the_ping() {
    let live = LiveLayout::new(2_000);
    let bound = 2 * crate::engine::CHANGE_CONFIG_WORST_CASE_BOUND_MS;
    let healthy_at = |at: u64| {
        {
            let inner = live.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            session.liveness.record(at);
            session.egress.ring.push(&[0x47; 188], at);
        }
        live.engine.watchdog_healthy_at(at)
    };
    let (entered, at_claim) = oneshot::channel();
    let (resume_claim, held) = oneshot::channel();
    CLAIM_HELD
        .lock()
        .push((Arc::as_ptr(&live.engine) as usize, (entered, held)));
    let (at_write, resume_write) = hold_next_write(&live.element);
    let mut apply = Peer::connect(&live.server).await;
    apply
        .send("change-config", live.change("stuck", &live.next))
        .await;
    timeout(BOUND, at_claim)
        .await
        .expect("the change never claimed")
        .unwrap();
    let before_lock = healthy_at(live.engine.now_ms() + bound + 1);
    let locking = live.engine.now_ms();
    resume_claim.send(()).unwrap();
    timeout(BOUND, at_write)
        .await
        .expect("the change never reached its layout write")
        .unwrap();
    let locked = live.engine.now_ms();
    let inside = healthy_at(locking + bound);
    let stuck = healthy_at(locked + bound + 1);
    resume_write.send(()).unwrap();
    let applied = timeout(BOUND, apply.next())
        .await
        .expect("the change never replied");
    let settled = healthy_at(locked + bound + 1);
    assert_eq!(applied["result"]["phase"], "applied", "{applied}");
    assert_eq!(
        (before_lock, inside, stuck, settled),
        (true, true, false, true),
        "(before its lock, inside the bound, past it, settled)"
    );
}

/// The change's one native step before the lifecycle lock, its READY trial, is
/// held to the same rule: held inside the trial with the lock free, the ping
/// continues within twice the published bound and is withheld past it, and the
/// trial's stamp ends with the trial.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_ready_trial_stuck_past_twice_the_bound_withholds_the_ping() {
    let live = LiveLayout::new(50);
    let _trial = ReadyTrial::new(&live.engine, "stuck");
    let bound = 2 * crate::engine::CHANGE_CONFIG_WORST_CASE_BOUND_MS;
    let healthy_at = |at: u64| {
        {
            let inner = live.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            session.liveness.record(at);
            session.egress.ring.push(&[0x47; 188], at);
        }
        live.engine.watchdog_healthy_at(at)
    };
    let (entered, at_trial) = oneshot::channel();
    let (resume, held) = mpsc::channel();
    READY_TRIAL_HELD
        .lock()
        .push((Arc::as_ptr(&live.engine) as usize, (entered, held)));
    let mut apply = Peer::connect(&live.server).await;
    let mut stop = Peer::connect(&live.server).await;
    let trialing = live.engine.now_ms();
    apply
        .send(
            "change-config",
            json!({"stream_id":live.stream,"attempt_id":"stuck","resolution":"1280x720"}),
        )
        .await;
    timeout(BOUND, at_trial)
        .await
        .expect("the Apply never reached its READY trial")
        .unwrap();
    let (held_at, held_since) = (live.engine.now_ms(), std::time::Instant::now());
    let unlocked = live.engine.lifecycle.try_lock().is_ok();
    let inside = healthy_at(trialing + bound);
    let stuck = healthy_at(held_at + bound + 1);
    // The Stop refuses the trial at its admission once it resumes.
    let stopped = stop
        .call("stop", json!({"attempt_id":live.stream,"cause":"client"}))
        .await;
    resume.send(()).unwrap();
    let refused = timeout(BOUND, apply.next())
        .await
        .expect("the Apply never replied");
    // A holder that took the lock after the trial may have stamped since.
    let cleared = live
        .engine
        .lifecycle
        .stuck_since()
        .is_none_or(|at| at > held_since);
    assert_eq!(
        (unlocked, inside, stuck, cleared),
        (true, true, false, true),
        "(lock free, inside the bound, past it, trial stamp cleared): {refused} {stopped}"
    );
}

/// A change that unwinds right after its claim, before anything else in its
/// claim's section runs, leaves no claim behind: its guard already existed, so
/// the next change is admitted and applies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_change_unwound_right_after_its_claim_leaves_no_claim_behind() {
    let live = LiveLayout::new(2_000);
    CHANGE_PANIC
        .lock()
        .push((Arc::as_ptr(&live.engine) as usize, "claimed"));
    let params: cerastream_ipc::messages::ChangeConfigParams =
        serde_json::from_value(live.change("unwound", &live.next)).unwrap();
    let engine = Arc::clone(&live.engine);
    let unwound = tokio::spawn(async move { engine.change_config_impl(params).await }).await;
    assert!(
        unwound.is_err_and(|error| error.is_panic()),
        "the change never unwound after its claim"
    );
    let mut apply = Peer::connect(&live.server).await;
    let next = apply
        .call("change-config", live.change("next", &live.next))
        .await;
    assert_eq!(
        next["result"]["phase"], "applied",
        "a change that unwound after its claim left it held: {next}"
    );
}

/// B-P8b: a refused forward write whose undo is proven keeps the stream and
/// says `reverted`, once (owner decision: a proven restore reads `reverted`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_proven_undo_keeps_the_stream() {
    let live = LiveLayout::new(2_000);
    WRITE_REFUSED.lock().push((
        live.element.clone(),
        CompositionProperty::Layout(live.next.layout),
    ));
    let mut apply = Peer::connect(&live.server).await;
    let mut changes = Peer::connect(&live.server).await;
    subscribe(&mut changes, json!({"topics":["config-change"]})).await;
    let reverted = apply
        .call("change-config", live.change("refused", &live.next))
        .await;
    assert_eq!(
        (&reverted["result"]["phase"], &reverted["result"]["state"]),
        (&json!("reverted"), &json!("streaming")),
        "a proven undo ended the stream: {reverted}"
    );
    let marker: CompositionConfig = serde_json::from_value(
        json!({"secondary_input_id":live.next.secondary_input_id,"layout":"pbp-top-bottom"}),
    )
    .unwrap();
    let marked = apply
        .call("change-config", live.change("marker", &marker))
        .await;
    let frames = frames_until(&live.engine, &mut changes, |frame| {
        frame["attempt_id"] == "marker"
    })
    .await;
    let ended = terminals(&frames, "refused");
    assert_eq!(ended.len(), 1, "{frames:?}");
    assert_terminal(ended[0], "reverted", reverted["result"]["reason"].as_str());
    assert!(live.wrote(&live.current), "the undo was not written");
    assert_eq!(marked["result"]["phase"], "applied", "{marked}");
}

/// B-P8: a refused undo never says `reverted`: the change ends the stream with
/// one `rollback_failed` that names the refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_refused_undo_never_reads_reverted() {
    let live = LiveLayout::new(2_000);
    for layout in [live.next.layout, live.current.layout] {
        WRITE_REFUSED
            .lock()
            .push((live.element.clone(), CompositionProperty::Layout(layout)));
    }
    let mut observer = watch(&live.server).await;
    let mut apply = Peer::connect(&live.server).await;
    let ended = apply
        .call("change-config", live.change("unrestored", &live.next))
        .await;
    let result = &ended["result"];
    assert_eq!(
        result["phase"], "rollback_failed",
        "a refused undo read reverted: {ended}"
    );
    let frames = frames_until(&live.engine, &mut observer, vacant).await;
    assert!(
        result["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("composition layout undo refused")),
        "{ended}"
    );
    assert_ne!(result["state"], "streaming", "{ended}");
    let published = terminals(&frames, "unrestored");
    assert_eq!(published.len(), 1, "{frames:?}");
    assert_terminal(published[0], "rollback_failed", result["reason"].as_str());
}

/// B-P7: the claim keeps the change's record while a native job's custody
/// lives: the RPC's handle can go first, and the claim's fallback announces
/// `internal_error` only when the custody drops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_job_custody_keeps_the_change_claimed() {
    let live = LiveLayout::new(2_000);
    let mut apply = Peer::connect(&live.server).await;
    let mut changes = Peer::connect(&live.server).await;
    subscribe(&mut changes, json!({"topics":["config-change"]})).await;
    let claim = live.engine.test_claim_change("held", CutIn::Layout);
    let custody = {
        let inner = live.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        live.engine
            .admit_native(
                &inner,
                &session.pipeline,
                &session.native,
                CutIn::Layout,
                Some(Arc::clone(&claim)),
            )
            .expect("the job is admitted")
    };
    drop(claim);
    let refused = apply
        .call("change-config", live.change("next", &live.next))
        .await;
    drop(custody);
    let fallback = timeout(BOUND, changes.next())
        .await
        .expect("the claim's fallback announced nothing")["params"]
        .clone();
    let admitted = apply
        .call("change-config", live.change("next", &live.next))
        .await;
    assert_eq!(
        refused["error"]["data"]["code"], "cerastream.state.already_streaming",
        "a change was admitted while the job held the claim: {refused}"
    );
    assert_eq!(fallback["attempt_id"], "held", "{fallback}");
    assert_terminal(&fallback, "rollback_failed", Some("internal_error"));
    assert_eq!(admitted["result"]["phase"], "applied", "{admitted}");
}

/// B-P2: the graphless exit (report 11.3). A Stop accepted while the Apply's
/// rebuild is held publishes the change's one terminal, `stopped`, before the
/// Stopping edge its own section publishes (r18 B2.4 rule 4).
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stageb_a_stop_during_a_rebuild_announces_one_terminal_before_its_edge() {
    let (engine, server, gate) = gated_setup(2, &[]);
    let mut apply = Peer::connect(&server).await;
    let mut stop = Peer::connect(&server).await;
    let stream = start_scoped(&mut apply).await;
    let mut observer = watch(&server).await;
    apply
        .send(
            "change-config",
            json!({"stream_id":stream,"attempt_id":"rebuild","resolution":"1280x720"}),
        )
        .await;
    entered(&gate).await;
    stop.send("stop", json!({"attempt_id":stream,"cause":"operator"}))
        .await;
    let accepted = frames_until(&engine, &mut observer, |frame| {
        frame["type"] == "status" && frame["state"] == "stopping"
    })
    .await;
    gate.release.send(()).unwrap();
    let applied = timeout(BOUND, apply.next())
        .await
        .expect("the Apply never replied");
    let mut frames = accepted.clone();
    frames.extend(frames_until(&engine, &mut observer, vacant).await);
    assert_eq!(
        (&applied["result"]["phase"], &applied["result"]["reason"]),
        (&json!("rollback_failed"), &json!("stopped")),
        "the Apply did not end stopped: {applied}"
    );
    let published = terminals(&frames, "rebuild");
    assert_eq!(published.len(), 1, "{frames:?}");
    assert_terminal(published[0], "rollback_failed", Some("stopped"));
    assert!(
        !terminals(&accepted, "rebuild").is_empty(),
        "the Stopping edge went out before the change's terminal: {accepted:?}"
    );
}

/// B-P13 (round-5 form): a client Stop accepted while the Apply's candidate
/// is building, whose connect then fails, ends the change `stopped`, ends the
/// stream exactly once and never publishes another stream id.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stageb_a_client_stop_during_a_failed_rebuild_ends_one_identity() {
    let (engine, server, gate) = gated_setup(2, &[2]);
    let mut apply = Peer::connect(&server).await;
    let mut stop = Peer::connect(&server).await;
    let stream = start_scoped(&mut apply).await;
    engine.force_known_good(race_start_params());
    let mut observer = watch(&server).await;
    apply
        .send(
            "change-config",
            json!({"stream_id":stream,"attempt_id":"candidate","resolution":"1280x720"}),
        )
        .await;
    entered(&gate).await;
    stop.send("stop", json!({"attempt_id":stream,"cause":"client"}))
        .await;
    let mut frames = frames_until(&engine, &mut observer, |frame| {
        frame["stop_cause"] == "client"
    })
    .await;
    gate.release.send(()).unwrap();
    let applied = timeout(BOUND, apply.next())
        .await
        .expect("the Apply never replied");
    frames.extend(frames_until(&engine, &mut observer, vacant).await);
    assert_eq!(
        (&applied["result"]["phase"], &applied["result"]["reason"]),
        (&json!("rollback_failed"), &json!("stopped")),
        "the client-stopped Apply did not end stopped: {applied}"
    );
    let published = terminals(&frames, "candidate");
    assert_eq!(published.len(), 1, "{frames:?}");
    assert_terminal(published[0], "rollback_failed", Some("stopped"));
    let streams: Vec<&Value> = frames
        .iter()
        .filter_map(|frame| frame.get("stream_id"))
        .filter(|id| **id != stream)
        .collect();
    assert!(
        streams.is_empty(),
        "another stream id appeared: {streams:?}"
    );
    let ends = frames
        .iter()
        .filter(|frame| frame["stop_settlement"]["attempt_id"] == stream)
        .count();
    assert_eq!(ends, 1, "{frames:?}");
}

/// B-P6: a failed announcement keeps the installed verdict: the Apply replies
/// `applied`, exactly one `applied` terminal goes out, the stream stays live.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_an_unwound_announcement_keeps_the_installed_verdict() {
    let (engine, server, _gate) = gated_setup(0, &[]);
    let mut apply = Peer::connect(&server).await;
    let stream = start_scoped(&mut apply).await;
    let mut changes = Peer::connect(&server).await;
    subscribe(&mut changes, json!({"topics":["config-change", "status"]})).await;
    CHANGE_PANIC
        .lock()
        .push((Arc::as_ptr(&engine) as usize, "announce"));
    let applied = apply
        .call(
            "change-config",
            json!({"stream_id":stream,"attempt_id":"unwound","resolution":"1280x720"}),
        )
        .await;
    let marked = apply
        .call(
            "change-config",
            json!({"stream_id":stream,"attempt_id":"marker","resolution":"1920x1080"}),
        )
        .await;
    let frames = frames_until(&engine, &mut changes, |frame| {
        frame["attempt_id"] == "marker"
    })
    .await;
    assert_eq!(
        (&applied["result"]["phase"], &applied["result"]["state"]),
        (&json!("applied"), &json!("streaming")),
        "the unwound Apply lost its installed verdict: {applied}"
    );
    let published = terminals(&frames, "unwound");
    assert_eq!(published.len(), 1, "{frames:?}");
    assert_terminal(published[0], "applied", None);
    let [.., result, status, _marker] = frames.as_slice() else {
        panic!("{frames:?}")
    };
    assert_eq!(result, published[0], "{frames:?}");
    assert_eq!(status["type"], "status");
    assert_eq!(status["attempt_id"], stream);
    assert!(status["active_encode"].is_object());
    assert_eq!(marked["result"]["phase"], "applied", "{marked}");
}

/// B-P11: both READY trials of one Apply are bound to the Apply's stream. A
/// Stop on another identity leaves them admitted; one accepted on the Apply's
/// stream refuses the Apply's trial and the rebuild's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_both_ready_trials_are_bound_to_the_apply_stream() {
    gst::init().unwrap();
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 0,
        ..ChangeDeadlines::PRODUCTION
    });
    let mut owner = LegacyStream::new().unwrap();
    owner.mark_committed();
    let id = owner.id.clone();
    {
        let mut inner = engine.inner.lock();
        inner.state = StreamState::Streaming;
        inner.legacy_stream = Some(owner);
        inner.session = Some(Session::fake(Arc::new(BuildTransport { fail: false })));
        // The rebuild's admission section registered its launch on the Apply path.
        inner.rebuild_cancel = Some((
            Arc::new(cerastream_transport::ReconnectCancel::default()),
            CutIn::Apply,
        ));
    }
    engine.admit_unclaimed("apply", CutIn::Apply);
    let trials = |engine: &Engine| {
        let change = engine.admit_change_trial("apply").map(drop);
        let gate = ReadyGate::of(&engine.inner.lock());
        let rebuild = gate.admit(&engine.inner.lock());
        (change, rebuild)
    };
    let elsewhere = engine
        .stop_targeted(LegacyStream::new().unwrap().id, StopCause::Operator, None)
        .await
        .unwrap();
    let before = trials(&engine);
    let accepted = engine
        .stop_targeted(id, StopCause::Operator, None)
        .await
        .unwrap();
    let after = trials(&engine);
    assert_eq!(elsewhere.outcome, Some(TargetedStopOutcome::NotTarget));
    assert!(
        before.0.is_ok() && before.1.is_ok(),
        "a Stop on another identity refused a trial: {before:?}"
    );
    assert_eq!(accepted.outcome, Some(TargetedStopOutcome::Retiring));
    assert!(
        matches!(after.0, Err(EngineError::NotStreaming)),
        "the Apply's trial was admitted after its Stop: {after:?}"
    );
    assert!(
        matches!(after.1, Err(EngineError::StartCancelled)),
        "the rebuild's trial was admitted after its Stop: {after:?}"
    );
}

/// The layouts and alphas a recording compositor was written, in order.
fn written(
    writes: &parking_lot::Mutex<Vec<CompositionProperty>>,
) -> (Vec<CompositionLayout>, Vec<f64>) {
    let writes = writes.lock();
    let layouts = writes
        .iter()
        .filter_map(|property| match property {
            CompositionProperty::Layout(layout) => Some(*layout),
            _ => None,
        })
        .collect();
    let alphas = writes
        .iter()
        .filter_map(|property| match property {
            CompositionProperty::Alpha(alpha) => Some(*alpha),
            _ => None,
        })
        .collect();
    (layouts, alphas)
}

/// Every frame to the first `config-change` of a marker change applied after
/// `attempt`: the bus publishes in order, so all of `attempt`'s frames are in.
async fn frames_to_marker(
    engine: &Engine,
    apply: &mut Peer,
    changes: &mut Peer,
    marker: Value,
) -> Vec<Value> {
    let marked = apply.call("change-config", marker).await;
    assert_eq!(marked["result"]["phase"], "applied", "{marked}");
    frames_until(engine, changes, |frame| frame["attempt_id"] == "marker").await
}

/// The stream ended (its end is the last frame) after one `rollback_failed`.
fn assert_one_unrestored_end(frames: &[Value], attempt: &str, reason: &Value, stream: &Value) {
    let published = terminals(frames, attempt);
    assert_eq!(published.len(), 1, "{frames:?}");
    assert_terminal(published[0], "rollback_failed", reason.as_str());
    let end = &frames.last().expect("the vacancy frame")["last_end"];
    assert_eq!(end["stream_id"], *stream, "{frames:?}");
    assert_eq!(end["outcome"], "released", "{frames:?}");
}

/// A committed legacy stream composing a primary and a secondary camera, where
/// a live Apply swaps the secondary. The old camera's leg (`fakesrc`) feeds
/// `sink`, which stands for the compositor and records its layout writes: a
/// `capsfilter` for audio refuses the replacement's link, a `fakesink` takes it.
struct CameraSwap {
    engine: Arc<Engine>,
    server: Server,
    stream: Value,
    sink: gst::Element,
    old_pad: gst::Pad,
    old_peer: gst::Pad,
    writes: Arc<parking_lot::Mutex<Vec<CompositionProperty>>>,
    params: StartParams,
    current: CompositionConfig,
    next: CompositionConfig,
}

impl CameraSwap {
    fn new(replacement_links: bool) -> Self {
        use crate::engine::capture::CaptureLegBuild;
        use crate::engine::capture_rebind::CaptureRebindCtx;
        use crate::engine::capture_resilience::OwnedCaptureLegBuild;
        use cerastream_core::graph::GraphSpec;
        use cerastream_core::sources::{DeviceRegistry, DiscoveredDevice, NullSink};
        use gst::prelude::*;

        gst::init().unwrap();
        let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Rk3588));
        engine.set_change_deadlines(ChangeDeadlines {
            teardown_ms: 2_000,
            ..ChangeDeadlines::PRODUCTION
        });
        let server = Server::new(engine.clone());
        let primary = DiscoveredDevice::video("primary", "/dev/video0");
        let old = DiscoveredDevice::video("secondary A", "/dev/video1");
        let new = DiscoveredDevice::video("secondary B", "/dev/video2");
        let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
        let now = std::time::Instant::now();
        for camera in [&primary, &old, &new] {
            registry.observe_added(camera.clone(), now);
        }
        registry.flush(now);
        *engine.device_registry_guard() = registry;
        let current: CompositionConfig =
            serde_json::from_value(json!({"secondary_input_id":old.id,"layout":"pip-top-right"}))
                .unwrap();
        let next: CompositionConfig = serde_json::from_value(
            json!({"secondary_input_id":new.id,"layout":"pbp-left-right","alpha":0.5}),
        )
        .unwrap();
        let mut params = race_start_params();
        params.pipeline = "auto".into();
        params.input_id = Some(primary.id.clone());
        params.composition = Some(current.clone());
        let mut session = Session::fake(Arc::new(BuildTransport { fail: false }));
        let src = gst::ElementFactory::make("fakesrc").build().unwrap();
        let sink = if replacement_links {
            gst::ElementFactory::make("fakesink").build().unwrap()
        } else {
            gst::ElementFactory::make("capsfilter")
                .property("caps", gst::Caps::builder("audio/x-raw").build())
                .build()
                .unwrap()
        };
        session.pipeline.add_many([&src, &sink]).unwrap();
        src.link(&sink).unwrap();
        let old_pad = sink.static_pad("sink").unwrap();
        let old_peer = src.static_pad("src").unwrap();
        session.legs.push(crate::engine::Leg {
            id: old.id.clone(),
            sink_pad: old_pad.clone(),
            elements: vec![src],
            is_capture: true,
            held_device: None,
            source_mode: None,
        });
        let writes = Arc::new(parking_lot::Mutex::new(Vec::new()));
        session.composition = Some(CompositionSession::fake(
            sink.clone(),
            primary.id,
            current.clone(),
            Arc::clone(&writes),
        ));
        let mut ctx = CaptureRebindCtx::fake_degraded_selected(&old.id);
        let resolved =
            crate::engine::session::resolve_session_encode(engine.platform, &params).unwrap();
        ctx.builds.insert(
            old.id.clone(),
            OwnedCaptureLegBuild::from_build(&CaptureLegBuild {
                out_caps: "video/x-raw",
                intent: resolved.intent,
                selected: Some(&old.id),
                overrides: &resolved.overrides,
                plan: engine.plan,
                video: resolved.video,
                input_mode: None,
            }),
        );
        session.rebind = Some(ctx);
        let mut spec = GraphSpec::new();
        spec.push(ElementSpec::new("videotestsrc").prop("num-buffers", "1"));
        *engine.layout_test_spec.lock() = Some(spec);
        let mut owner = LegacyStream::new().unwrap();
        owner.mark_committed();
        let stream = json!(owner.id);
        {
            let mut inner = engine.inner.lock();
            inner.state = StreamState::Streaming;
            inner.legacy_stream = Some(owner);
            inner.session = Some(session);
            inner.current_params = Some(params.clone());
            engine.publish_lifecycle(&inner, Event::status(StreamState::Streaming, false, None));
        }
        Self {
            engine,
            server,
            stream,
            sink,
            old_pad,
            old_peer,
            writes,
            params,
            current,
            next,
        }
    }

    fn change(&self, attempt: &str) -> Value {
        json!({"stream_id":self.stream,"attempt_id":attempt,"composition":self.next})
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_inset_undo_rebuilds_the_proven_pair() {
    use crate::engine::config_change::TestChangeIo;

    for relink in [true, false] {
        let swap = CameraSwap::new(true);
        let engine = &swap.engine;
        engine
            .inner
            .lock()
            .intent
            .on_operator_start(swap.params.clone());
        engine.force_known_good(swap.params.clone());
        WRITE_REFUSED
            .lock()
            .push((swap.sink.clone(), CompositionProperty::Alpha(0.5)));
        if relink {
            RELINK_REFUSED.lock().push(swap.sink.clone());
        } else {
            WRITE_REFUSED.lock().push((
                swap.sink.clone(),
                CompositionProperty::Layout(swap.current.layout),
            ));
        }
        *engine.test_change_io.lock() = Some(Arc::new(TestChangeIo::starting(Box::new(
            |engine, params| {
                let mut inner = engine.inner.lock();
                assert!(inner.session.is_none());
                let mut session = Session::fake(Arc::new(BuildTransport { fail: false }));
                session.active = params.input_id.clone().unwrap();
                inner.session = Some(session);
                inner.current_params = Some(params.clone());
                inner.state = StreamState::Streaming;
                Ok(())
            },
        ))));
        let mut apply = Peer::connect(&swap.server).await;
        let reply = apply.call("change-config", swap.change("swap")).await;
        assert_eq!(reply["result"]["phase"], "reverted", "{reply}");
        assert_eq!(reply["result"]["state"], "streaming");
        let inner = engine.inner.lock();
        assert_eq!(
            inner.current_params.as_ref().unwrap().composition.as_ref(),
            Some(&swap.current)
        );
        assert_eq!(
            inner.session.as_ref().unwrap().active,
            swap.params.input_id.as_ref().unwrap().as_str()
        );
    }
}

/// B-P14a (GPT S3 HIGH, restored): a camera swap whose layout fails after it
/// began relinks the old camera and writes the old layout back; that proven
/// restore reads `reverted` and the stream keeps streaming.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_camera_swap_restored_after_a_partial_layout_reads_reverted() {
    let swap = CameraSwap::new(true);
    WRITE_REFUSED
        .lock()
        .push((swap.sink.clone(), CompositionProperty::Alpha(0.5)));
    let mut apply = Peer::connect(&swap.server).await;
    let mut changes = Peer::connect(&swap.server).await;
    subscribe(&mut changes, json!({"topics":["config-change"]})).await;
    let reverted = apply.call("change-config", swap.change("swap")).await;
    assert_eq!(
        (&reverted["result"]["phase"], &reverted["result"]["state"]),
        (&json!("reverted"), &json!("streaming")),
        "a restored camera swap did not read reverted: {reverted}"
    );
    let (layouts, alphas) = written(&swap.writes);
    assert_eq!(
        (layouts.as_slice(), alphas.last()),
        (&[swap.next.layout, swap.current.layout][..], Some(&1.0)),
        "the partially written layout was not written back"
    );
    assert_eq!(
        swap.old_pad.peer().as_ref(),
        Some(&swap.old_peer),
        "the old camera was not relinked to its own source"
    );
    assert_eq!(
        swap.engine.inner.lock().current_params.as_ref(),
        Some(&swap.params)
    );
    let marker = json!({"stream_id":swap.stream,"attempt_id":"marker",
        "composition":{"secondary_input_id":swap.current.secondary_input_id,"layout":"pbp-top-bottom"}});
    let frames = frames_to_marker(&swap.engine, &mut apply, &mut changes, marker).await;
    let published = terminals(&frames, "swap");
    assert_eq!(published.len(), 1, "{frames:?}");
    assert_terminal(
        published[0],
        "reverted",
        reverted["result"]["reason"].as_str(),
    );
}

/// How a camera swap fails to put the graph back.
#[derive(Clone, Copy, PartialEq)]
enum Unrestored {
    /// The replacement never links, and the old link cannot be restored.
    Relink,
    /// The layout fails after it began, and the old link cannot be restored.
    RelinkAfterLayout,
    /// The layout fails after it began; the old link is restored but the
    /// layout write-back is refused.
    LayoutWriteBack,
}

/// A camera swap that cannot put the graph back: not `reverted`; the stream
/// ends with one `rollback_failed` naming what was lost.
async fn an_unrestored_camera_swap_ends_the_stream(case: Unrestored) {
    let swap = CameraSwap::new(case != Unrestored::Relink);
    let mut refused = Vec::new();
    if case != Unrestored::Relink {
        refused.push(CompositionProperty::Alpha(0.5));
    }
    if case == Unrestored::LayoutWriteBack {
        refused.push(CompositionProperty::Layout(swap.current.layout));
    } else {
        RELINK_REFUSED.lock().push(swap.sink.clone());
    }
    for property in refused {
        WRITE_REFUSED.lock().push((swap.sink.clone(), property));
    }
    let mut observer = watch(&swap.server).await;
    let mut apply = Peer::connect(&swap.server).await;
    let ended = apply.call("change-config", swap.change("swap")).await;
    let result = &ended["result"];
    assert_eq!(
        result["phase"], "rollback_failed",
        "an unrestored camera swap read reverted: {ended}"
    );
    let lost = if case == Unrestored::LayoutWriteBack {
        "composition layout undo refused"
    } else {
        "composition secondary link not restored"
    };
    assert!(
        result["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with(lost)),
        "{ended}"
    );
    assert_ne!(result["state"], "streaming", "{ended}");
    let forward = (case != Unrestored::Relink).then_some(&swap.next.layout);
    assert_eq!(
        written(&swap.writes).0.first(),
        forward,
        "the forward layout write was not as the case requires"
    );
    let frames = frames_until(&swap.engine, &mut observer, vacant).await;
    assert_one_unrestored_end(&frames, "swap", &result["reason"], &swap.stream);
}

/// B-P14b (GPT S3 HIGH, wrote nothing): the replacement's link fails and the
/// old link cannot be restored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_camera_swap_whose_old_link_cannot_be_restored_ends_the_stream() {
    an_unrestored_camera_swap_ends_the_stream(Unrestored::Relink).await;
}

/// B-P14c (GPT S3 HIGH, after a partial layout): the layout fails after it
/// began and the old link cannot be restored, though the layout write-back
/// itself would succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_camera_swap_unrestored_after_a_partial_layout_ends_the_stream() {
    an_unrestored_camera_swap_ends_the_stream(Unrestored::RelinkAfterLayout).await;
}

/// B-P14d (S4 review): the layout fails after it began, the old link is
/// restored, but the layout write-back is refused: still not `reverted`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_camera_swap_whose_layout_write_back_is_refused_ends_the_stream() {
    an_unrestored_camera_swap_ends_the_stream(Unrestored::LayoutWriteBack).await;
}

/// B-P8c: a layout-only change refused after its first setter wrote (a partial
/// mutation) is written back in full; that proven restore reads `reverted`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_layout_restored_after_a_partial_write_reads_reverted() {
    let live = LiveLayout::new(2_000);
    let next = CompositionConfig {
        alpha: Some(0.5),
        ..live.next.clone()
    };
    WRITE_REFUSED
        .lock()
        .push((live.element.clone(), CompositionProperty::Alpha(0.5)));
    let mut apply = Peer::connect(&live.server).await;
    let mut changes = Peer::connect(&live.server).await;
    subscribe(&mut changes, json!({"topics":["config-change"]})).await;
    let reverted = apply
        .call("change-config", live.change("partial", &next))
        .await;
    assert_eq!(
        (&reverted["result"]["phase"], &reverted["result"]["state"]),
        (&json!("reverted"), &json!("streaming")),
        "a restored partial layout did not read reverted: {reverted}"
    );
    let (layouts, alphas) = written(&live.writes);
    assert_eq!(
        (layouts.as_slice(), alphas.last()),
        (&[next.layout, live.current.layout][..], Some(&1.0)),
        "the partially written layout was not written back"
    );
    let marker: CompositionConfig = serde_json::from_value(
        json!({"secondary_input_id":live.next.secondary_input_id,"layout":"pbp-top-bottom"}),
    )
    .unwrap();
    let frames = frames_to_marker(
        &live.engine,
        &mut apply,
        &mut changes,
        live.change("marker", &marker),
    )
    .await;
    let published = terminals(&frames, "partial");
    assert_eq!(published.len(), 1, "{frames:?}");
    assert_terminal(
        published[0],
        "reverted",
        reverted["result"]["reason"].as_str(),
    );
}

/// B-P8d: a layout-only change refused after its first setter wrote, whose
/// write-back is refused, ends the stream with one `rollback_failed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_layout_unrestored_after_a_partial_write_ends_the_stream() {
    let live = LiveLayout::new(2_000);
    let next = CompositionConfig {
        alpha: Some(0.5),
        ..live.next.clone()
    };
    for refused in [
        CompositionProperty::Alpha(0.5),
        CompositionProperty::Layout(live.current.layout),
    ] {
        WRITE_REFUSED.lock().push((live.element.clone(), refused));
    }
    let mut observer = watch(&live.server).await;
    let mut apply = Peer::connect(&live.server).await;
    let ended = apply
        .call("change-config", live.change("partial", &next))
        .await;
    let result = &ended["result"];
    assert_eq!(
        result["phase"], "rollback_failed",
        "a partially written layout whose write-back was refused read reverted: {ended}"
    );
    assert!(
        result["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("composition layout undo refused")),
        "{ended}"
    );
    assert_ne!(result["state"], "streaming", "{ended}");
    assert_eq!(
        written(&live.writes).0.first(),
        Some(&next.layout),
        "no partial write happened"
    );
    let frames = frames_until(&live.engine, &mut observer, vacant).await;
    assert_one_unrestored_end(&frames, "partial", &result["reason"], &live.stream);
}

/// B-P15 (GPT S3 MEDIUM): the announcement of an unrestored change unwinds
/// once; the stream is retired anyway, and its terminal still goes out once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_an_unwound_unrestored_announcement_still_ends_the_stream() {
    let live = LiveLayout::new(2_000);
    for layout in [live.next.layout, live.current.layout] {
        WRITE_REFUSED
            .lock()
            .push((live.element.clone(), CompositionProperty::Layout(layout)));
    }
    CHANGE_PANIC
        .lock()
        .push((Arc::as_ptr(&live.engine) as usize, "announce"));
    let mut observer = watch(&live.server).await;
    let mut apply = Peer::connect(&live.server).await;
    let ended = apply
        .call("change-config", live.change("unrestored", &live.next))
        .await;
    let result = &ended["result"];
    assert_ne!(
        result["state"], "streaming",
        "the unrestored graph stayed live after its announcement unwound: {ended}"
    );
    assert_eq!(result["phase"], "rollback_failed", "{ended}");
    let frames = frames_until(&live.engine, &mut observer, vacant).await;
    assert_one_unrestored_end(&frames, "unrestored", &result["reason"], &live.stream);
    // The one exception to terminal-before-Stopping (B2.4 rule 4): the
    // announcement unwound, so the retirement's Stopping edge goes out first
    // and the change's unwind handler announces the still-owed terminal after.
    let position = |found: fn(&Value) -> bool| frames.iter().position(found);
    let edge = position(|frame| frame["type"] == "status" && frame["state"] == "stopping");
    let owed =
        position(|frame| frame["type"] == "config-change" && frame["phase"] == "rollback_failed");
    assert!(
        matches!((edge, owed), (Some(edge), Some(owed)) if edge < owed),
        "the owed terminal no longer follows the Stopping edge after an unwound announcement: {frames:?}"
    );
}

/// A READY trial stand-in that leaves a file once it reaches READY. Dropped
/// before its engine, it unregisters itself, so no later engine at the same
/// address inherits it.
struct ReadyTrial {
    engine: usize,
    path: std::path::PathBuf,
}

impl ReadyTrial {
    fn new(engine: &Arc<Engine>, tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("stageb-ready-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let engine = Arc::as_ptr(engine) as usize;
        READY_TRIAL_SPEC.lock().push((
            engine,
            ElementSpec::new("filesink").prop("location", path.to_string_lossy().into_owned()),
        ));
        Self { engine, path }
    }

    fn ran(&self) -> bool {
        self.path.exists()
    }
}

impl Drop for ReadyTrial {
    fn drop(&mut self) {
        READY_TRIAL_SPEC
            .lock()
            .retain(|(engine, _)| *engine != self.engine);
        let _ = std::fs::remove_file(&self.path);
    }
}

/// B-P11 (wire, site 1): a Stop accepted on the Apply's stream after its claim
/// refuses the Apply's READY trial at `change-config`'s own call site.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_an_apply_stopped_before_its_ready_trial_never_runs_it() {
    let live = LiveLayout::new(50);
    let trial = ReadyTrial::new(&live.engine, "apply");
    let (entered, at_claim) = oneshot::channel();
    let (resume, held) = oneshot::channel();
    CLAIM_HELD
        .lock()
        .push((Arc::as_ptr(&live.engine) as usize, (entered, held)));
    let mut apply = Peer::connect(&live.server).await;
    let mut stop = Peer::connect(&live.server).await;
    apply
        .send(
            "change-config",
            json!({"stream_id":live.stream,"attempt_id":"trial","resolution":"1280x720"}),
        )
        .await;
    timeout(BOUND, at_claim)
        .await
        .expect("the Apply never reached its claim")
        .unwrap();
    let stopped = stop
        .call("stop", json!({"attempt_id":live.stream,"cause":"client"}))
        .await;
    resume.send(()).unwrap();
    let refused = timeout(BOUND, apply.next())
        .await
        .expect("the Apply never replied");
    let ran = trial.ran();
    assert!(
        !ran,
        "the Apply's READY trial ran after its Stop: {refused}"
    );
    assert_eq!(
        refused["error"]["data"]["code"], "cerastream.state.not_streaming",
        "{refused}"
    );
    assert!(stopped["result"]["outcome"].is_string(), "{stopped}");
}

/// B-P11 (wire, site 2): a Stop accepted on a launching identity just before
/// its build's READY trial refuses the trial at the build's own call site.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_launch_stopped_before_its_ready_trial_never_runs_it() {
    use cerastream_core::sources::{DeviceRegistry, DiscoveredDevice, NullSink};

    gst::init().unwrap();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Rk3588));
    engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 50,
        ..ChangeDeadlines::PRODUCTION
    });
    let server = Server::new(engine.clone());
    let primary = DiscoveredDevice::video("primary", "/dev/video0");
    let secondary = DiscoveredDevice::video("secondary", "/dev/video1");
    let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
    let now = std::time::Instant::now();
    for camera in [&primary, &secondary] {
        registry.observe_added(camera.clone(), now);
    }
    registry.flush(now);
    *engine.device_registry_guard() = registry;
    let trial = ReadyTrial::new(&engine, "launch");
    let (entered, at_trial) = oneshot::channel();
    let (resume, held) = mpsc::channel();
    READY_TRIAL_HELD
        .lock()
        .push((Arc::as_ptr(&engine) as usize, (entered, held)));
    let mut start = Peer::connect(&server).await;
    let mut stop = Peer::connect(&server).await;
    let mut observer = watch(&server).await;
    let id = start.prepare().await;
    let mut params = race_start_params();
    params.pipeline = "auto".into();
    params.input_id = Some(primary.id.clone());
    params.composition = Some(
        serde_json::from_value(json!({"secondary_input_id":secondary.id,"layout":"pip-top-right"}))
            .unwrap(),
    );
    let mut request = serde_json::to_value(params).unwrap();
    request["attempt_id"] = id.clone();
    start.send("start", request).await;
    timeout(BOUND, at_trial)
        .await
        .expect("the launch never reached its READY trial")
        .unwrap();
    stop.send("stop", json!({"attempt_id":id,"cause":"client"}))
        .await;
    frames_until(&engine, &mut observer, |frame| {
        frame["type"] == "status" && frame["state"] == "stopping"
    })
    .await;
    resume.send(()).unwrap();
    let refused = timeout(BOUND, start.next())
        .await
        .expect("the Start never replied");
    let ran = trial.ran();
    assert!(
        !ran,
        "the launch's READY trial ran after its Stop: {refused}"
    );
    assert_eq!(
        refused["error"]["data"]["code"], "cerastream.state.start_cancelled",
        "{refused}"
    );
}

/// The exact receipt key of `attempt` on `stream`, in this engine process.
fn receipt_key(stream: &Value, attempt: &str) -> Value {
    json!({"instance_id":cerastream_ipc::instance_id(),"stream_id":stream,"attempt_id":attempt})
}

/// One request on a new connection, as a consumer that lost its own makes it.
async fn afresh(server: &Server, method: &str, params: Value) -> Value {
    Peer::connect(server).await.call(method, params).await
}

/// A kept receipt is written when the change installs, before its reply, and
/// outlives the Apply's connection, the stream's release and a repeated Stop.
/// Only its exact key reads it; its acknowledgement retires it once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_receipt_outlives_its_connection_the_release_and_a_repeated_stop() {
    let live = LiveLayout::new(50);
    let mut observer = watch(&live.server).await;
    let mut apply = Peer::connect(&live.server).await;
    let mut stop = Peer::connect(&live.server).await;
    let (entered, at_install) = oneshot::channel();
    let (resume, wait) = mpsc::channel();
    INSTALLED_HELD
        .lock()
        .push((live.element.clone(), (entered, wait)));
    let key = receipt_key(&live.stream, "kept");
    let mut request = live.change("kept", &live.next);
    request["receipt"] = json!(true);
    apply.send("change-config", request).await;
    timeout(BOUND, at_install)
        .await
        .expect("the install was never reached")
        .unwrap();
    let installed = afresh(&live.server, "get-change-receipt", key.clone()).await;
    stop.send("stop", json!({"attempt_id":live.stream,"cause":"operator"}))
        .await;
    resume.send(()).unwrap();
    let applied = timeout(BOUND, apply.next())
        .await
        .expect("the Apply never replied");
    drop(apply);
    let end = frames_until(&live.engine, &mut observer, vacant).await;
    let repeated = stop
        .call("stop", json!({"attempt_id":live.stream,"cause":"operator"}))
        .await;
    let released = afresh(&live.server, "get-change-receipt", key.clone()).await;
    let other = json!(LegacyStream::new().unwrap().id);
    let mut reader = Peer::connect(&live.server).await;
    let mut missed = Vec::new();
    for miss in [
        receipt_key(&other, "kept"),
        receipt_key(&live.stream, "other"),
        json!({"instance_id":NEVER_SEEN,"stream_id":live.stream,"attempt_id":"kept"}),
    ] {
        missed.push(reader.call("get-change-receipt", miss).await["result"].clone());
    }
    let retired = reader.call("ack-change-receipt", key.clone()).await;
    let again = reader.call("ack-change-receipt", key.clone()).await;
    let gone = reader.call("get-change-receipt", key).await;

    let settled = json!({"status":"settled","phase":"applied"});
    assert_eq!(
        installed["result"], settled,
        "the install kept no receipt: {installed}"
    );
    assert_eq!(applied["result"]["phase"], "applied", "{applied}");
    assert_end(end.last().unwrap(), &live.stream, "released", "operator");
    assert_eq!(repeated["result"]["outcome"], "not_target", "{repeated}");
    assert_eq!(
        released["result"], settled,
        "the release lost the receipt: {released}"
    );
    assert_eq!(
        missed,
        [
            json!({"status":"not_found"}),
            json!({"status":"not_found"}),
            json!({"status":"instance_mismatch"}),
        ]
    );
    assert_eq!(retired["result"], json!({"retired":true}), "{retired}");
    assert_eq!(again["result"], json!({"retired":false}), "{again}");
    assert_eq!(gone["result"], json!({"status":"not_found"}), "{gone}");
}

/// A targeted Stop of either cause a consumer sends, cutting into a rebuild,
/// keeps `stopped` in the receipt: a new connection reads it while the engine
/// is Idle and again once a later stream is live.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stageb_a_receipt_keeps_the_stop_that_cut_a_rebuild_for_either_cause() {
    let stopped = json!({"status":"settled","phase":"rollback_failed","reason":"stopped"});
    for cause in ["operator", "reconfigure"] {
        let (engine, server, gate) = gated_setup(2, &[]);
        let mut apply = Peer::connect(&server).await;
        let mut stop = Peer::connect(&server).await;
        let stream = start_scoped(&mut apply).await;
        let mut observer = watch(&server).await;
        apply
            .send(
                "change-config",
                json!({"stream_id":stream,"attempt_id":"rebuild","resolution":"1280x720","receipt":true}),
            )
            .await;
        entered(&gate).await;
        stop.send("stop", json!({"attempt_id":stream,"cause":cause}))
            .await;
        frames_until(&engine, &mut observer, |frame| {
            frame["type"] == "status" && frame["state"] == "stopping"
        })
        .await;
        gate.release.send(()).unwrap();
        let applied = timeout(BOUND, apply.next())
            .await
            .expect("the Apply never replied");
        drop(apply);
        frames_until(&engine, &mut observer, vacant).await;
        let key = receipt_key(&stream, "rebuild");
        let idle = afresh(&server, "get-change-receipt", key.clone()).await;
        let mut next = Peer::connect(&server).await;
        let later = start_scoped(&mut next).await;
        let on_later = afresh(&server, "get-change-receipt", key).await;
        assert_eq!(
            (&applied["result"]["phase"], &applied["result"]["reason"]),
            (&json!("rollback_failed"), &json!("stopped")),
            "{cause}: {applied}"
        );
        assert_eq!(idle["result"], stopped, "{cause}: {idle}");
        assert_ne!(later, stream, "{cause}");
        assert_eq!(on_later["result"], stopped, "{cause}: {on_later}");
    }
}

/// Admission keeps a receipt only for a keyed request, refuses a resend of a
/// kept key without running it, and at the bound refuses the next request
/// rather than drop an unacknowledged receipt; an acknowledgement frees room.
/// A change that asks for no receipt keeps its reply shape, keeps nothing and
/// is never refused for room.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_receipt_admission_refuses_a_resend_and_a_full_table_but_no_old_peer() {
    let (engine, server, _gate) = gated_setup(0, &[]);
    let mut apply = Peer::connect(&server).await;
    let stream = start_scoped(&mut apply).await;
    let caps = apply.call("get-capabilities", Value::Null).await;
    let keyed = |attempt: &str| json!({"stream_id":stream,"attempt_id":attempt,"resolution":"1280x720","receipt":true});
    let first = apply.call("change-config", keyed("first")).await;
    let mut changes = Peer::connect(&server).await;
    subscribe(&mut changes, json!({"topics":["config-change"]})).await;
    let resent = apply.call("change-config", keyed("first")).await;
    let unkeyed = apply
        .call(
            "change-config",
            json!({"stream_id":stream,"resolution":"1280x720","receipt":true}),
        )
        .await;
    {
        let id: StartAttemptId = serde_json::from_value(stream.clone()).unwrap();
        let mut inner = engine.inner.lock();
        for n in 1..CAPACITY {
            let attempt = format!("fill-{n}");
            let change = &mut inner.stop_ledger.change;
            assert!(change.admit(&attempt, Some(id.clone()), CutIn::Apply, true));
            change.decide(&attempt, Terminal::stopped());
            change.release(&attempt);
        }
    }
    let full = apply.call("change-config", keyed("over")).await;
    let legacy = apply
        .call(
            "change-config",
            json!({"stream_id":stream,"attempt_id":"legacy","resolution":"1920x1080"}),
        )
        .await;
    let first_kept = afresh(&server, "get-change-receipt", receipt_key(&stream, "first")).await;
    let legacy_kept = afresh(
        &server,
        "get-change-receipt",
        receipt_key(&stream, "legacy"),
    )
    .await;
    let retired = afresh(&server, "ack-change-receipt", receipt_key(&stream, "first")).await;
    let over = apply.call("change-config", keyed("over")).await;
    let over_kept = afresh(&server, "get-change-receipt", receipt_key(&stream, "over")).await;
    let frames = frames_until(&engine, &mut changes, |frame| {
        frame["attempt_id"] == "over" && frame["phase"] != "applying"
    })
    .await;

    let features = caps["result"]["features"].as_array().expect("features");
    assert!(features.contains(&json!("change-receipt")), "{caps}");
    assert_eq!(first["result"]["phase"], "applied", "{first}");
    for (refused, token) in [
        (&resent, CHANGE_RECEIPT_DUPLICATE),
        (&unkeyed, CHANGE_RECEIPT_KEY_REQUIRED),
    ] {
        assert_eq!(
            refused["error"]["data"]["code"], "cerastream.params.invalid",
            "{refused}"
        );
        let message = refused["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(token), "{refused}");
    }
    assert!(
        frames.iter().all(|frame| frame["attempt_id"] != "first"),
        "a refused resend ran another Apply: {frames:?}"
    );
    assert_eq!(full["error"]["code"], -32011, "{full}");
    assert_eq!(
        full["error"]["data"],
        json!({"code":"cerastream.state.change_receipt_capacity","reason":"change-receipt-capacity"}),
        "{full}"
    );
    let shape: Vec<&String> = legacy["result"]
        .as_object()
        .expect("result")
        .keys()
        .collect();
    assert_eq!(shape, ["attempt_id", "phase", "state"], "{legacy}");
    assert_eq!(legacy["result"]["phase"], "applied", "{legacy}");
    let applied = json!({"status":"settled","phase":"applied"});
    assert_eq!(first_kept["result"], applied, "{first_kept}");
    assert_eq!(legacy_kept["result"], json!({"status":"not_found"}));
    assert_eq!(retired["result"], json!({"retired":true}), "{retired}");
    assert_eq!(over["result"]["phase"], "applied", "{over}");
    assert_eq!(over_kept["result"], applied, "{over_kept}");
    let runs = frames
        .iter()
        .filter(|frame| frame["attempt_id"] == "over" && frame["phase"] == "applying")
        .count();
    assert_eq!(runs, 1, "the refused request ran: {frames:?}");
}
