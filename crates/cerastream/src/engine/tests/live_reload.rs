//! `reload-config` with `live_only`: all or nothing against one named stream,
//! never an idle reload, never a lifecycle wait. Unflagged requests keep today's
//! idle-safe writes.

use std::sync::mpsc;

use cerastream_core::sources::DeviceRegistry;
use cerastream_ipc::events::{FailoverRatePolicy, TransitionKind};
use cerastream_ipc::messages::{PreviewEncodeMode, ReloadConfigParams, ReloadLive};

use super::lifecycle_authority::{
    assert_end, assert_view, entered, gated_setup, observe, request_transition, until,
    until_reaping, view,
};
use super::*;
use crate::engine::audio_backend::{AudioMonitorFactory, AudioMonitorHandle};
use crate::engine::encode::encoder_bitrate_kbps;
use crate::engine::lifecycle::StopLockWitness;
use crate::engine::mic_routes::tests::{Fixture, FIRST};
use crate::engine::preview_encode::preview_capability;
use crate::engine::tests::attempt_start::verified_graph::{launch, started, test_engine, tone};

const NEVER_SEEN: &str = "f40cf49d-8284-4fab-b1b5-91e11b77432b";

#[derive(Default)]
struct Recording {
    starts: AtomicUsize,
}

struct RecordingHandle;

impl AudioMonitorHandle for RecordingHandle {
    fn wait_initial_enumeration(&self, _: Duration) -> bool {
        true
    }
    fn stop(&mut self) {}
}

impl AudioMonitorFactory for Recording {
    fn start(
        &self,
        _: Arc<std::sync::Mutex<DeviceRegistry>>,
        _: AudioBackend,
    ) -> Result<Box<dyn AudioMonitorHandle>, String> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(RecordingHandle))
    }
}

fn record_monitor(engine: &Engine) -> AudioBackend {
    engine
        .install_test_audio_monitor(Arc::new(Recording::default()))
        .unwrap();
    let initial = engine.cfg.lock().audio.backend;
    assert_eq!(engine.monitor_backend(), Some(initial));
    initial
}

fn other(backend: AudioBackend) -> AudioBackend {
    match backend {
        AudioBackend::Alsa => AudioBackend::Pipewire,
        AudioBackend::Pipewire => AudioBackend::Alsa,
    }
}

#[test]
fn audio_backend_reload_keeps_committed_and_pending_video() {
    use cerastream_core::sources::{DiscoveredDevice, NullSink};

    let debounce = Duration::from_millis(10);
    let registry = Arc::new(std::sync::Mutex::new(DeviceRegistry::with_debounce(
        debounce,
        Arc::new(NullSink),
    )));
    let factory = Arc::new(Recording::default());
    let mut monitor = crate::engine::audio_backend::AudioMonitorController::new(
        Arc::clone(&registry),
        factory.clone(),
    );
    monitor.start_initial(AudioBackend::Alsa).unwrap();
    let first = DiscoveredDevice::video("already listed", "/dev/video0");
    let pending = DiscoveredDevice::video("not yet listed", "/dev/video1");
    let now = std::time::Instant::now();
    {
        let mut rows = registry.lock().unwrap();
        rows.observe_added(first.clone(), now);
        rows.flush(now + debounce);
        rows.observe_added(pending.clone(), now + debounce);
    }
    monitor.apply(AudioBackend::Pipewire).unwrap();
    let mut rows = registry.lock().unwrap();
    assert_eq!(factory.starts.load(Ordering::SeqCst), 2);
    assert_eq!(rows.list(), [&first]);
    rows.flush(now + debounce * 2);
    assert_eq!(rows.list(), [&first, &pending]);
}

fn wire(backend: AudioBackend) -> Value {
    serde_json::to_value(backend).unwrap()
}

fn flagged(stream: &Value, fields: Value) -> Value {
    let mut request = json!({"live_only": true, "stream_id": stream});
    for (key, value) in fields.as_object().unwrap() {
        request[key] = value.clone();
    }
    request
}

type ArmedRestart = (AudioBackend, mpsc::Sender<()>, mpsc::Receiver<()>);

/// A device monitor whose restart to an armed backend is held INSIDE the native
/// call, while the monitor lock is held, until the test resumes it.
#[derive(Default)]
struct GatedMonitor {
    armed: parking_lot::Mutex<std::collections::VecDeque<ArmedRestart>>,
    /// Restarts that reached their gate, counted inside the native call.
    entered: AtomicUsize,
}

impl AudioMonitorFactory for GatedMonitor {
    fn start(
        &self,
        _: Arc<std::sync::Mutex<DeviceRegistry>>,
        backend: AudioBackend,
    ) -> Result<Box<dyn AudioMonitorHandle>, String> {
        let gate = {
            let mut armed = self.armed.lock();
            let next = armed.front().is_some_and(|(wanted, ..)| *wanted == backend);
            next.then(|| armed.pop_front()).flatten()
        };
        if let Some((_, entered, resume)) = gate {
            self.entered.fetch_add(1, Ordering::SeqCst);
            entered.send(()).expect("native restore observer");
            tokio::task::block_in_place(|| resume.recv_timeout(Duration::from_secs(10)))
                .expect("resume native restore");
        }
        Ok(Box::new(RecordingHandle))
    }
}

type NativeGate = (mpsc::Receiver<()>, mpsc::Sender<()>);

/// Install the gated monitor, then hold one native restart per armed backend.
fn gate_native_restores(engine: &Engine, backends: [AudioBackend; 3]) -> Vec<NativeGate> {
    gated_monitor(engine, backends).1
}

/// [`gate_native_restores`], keeping the monitor to count native entries.
fn gated_monitor(
    engine: &Engine,
    backends: [AudioBackend; 3],
) -> (Arc<GatedMonitor>, Vec<NativeGate>) {
    let monitor = Arc::new(GatedMonitor::default());
    engine.install_test_audio_monitor(monitor.clone()).unwrap();
    let mut gates = Vec::new();
    for backend in backends {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        monitor
            .armed
            .lock()
            .push_back((backend, entered_tx, resume_rx));
        gates.push((entered_rx, resume_tx));
    }
    (monitor, gates)
}

fn wait_native(gate: &NativeGate) {
    tokio::task::block_in_place(|| gate.0.recv_timeout(Duration::from_secs(5)))
        .expect("the native restore was not entered");
}

/// Start a stream whose own backend differs from the saved one, so each restore
/// is a real native restart.
fn moved_backend_start(backend: AudioBackend) -> Value {
    let mut params = serde_json::to_value(race_start_params()).unwrap();
    params["audio"] = json!({"backend": wire(backend)});
    params
}

async fn reload(peer: &mut Peer, request: Value) -> Value {
    let reply = peer.call("reload-config", request).await;
    assert!(reply.get("result").is_some(), "{reply}");
    reply["result"].clone()
}

fn live_max(engine: &Engine) -> u32 {
    engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .bounds
        .get()
        .max_kbps
}

// ---- G10. live_only ----

#[tokio::test]
async fn g10_with_no_named_stream_nothing_is_written() {
    let (engine, _, server) = setup();
    let initial = engine.cfg.lock().audio.backend;
    let (mut observer, _) = observe(&server).await;
    let mut peer = Peer::connect(&server).await;
    let reserved = peer.prepare().await;
    for target in [json!(NEVER_SEEN), reserved] {
        let result = reload(
            &mut peer,
            flagged(
                &target,
                json!({
                    "bitrate": {"min_bitrate": 500, "max_bitrate": 4000},
                    "audio": {"backend": wire(other(initial)), "meter_device": "hw:1,0"},
                    "failover_rate_policy": "adapt",
                    "preview_encode": "software"
                }),
            ),
        )
        .await;
        assert_eq!(result["live"], "not_live", "{result}");
        assert_eq!(result["applied"], json!({}), "{result}");
    }
    assert_eq!(engine.cfg.lock().audio.backend, initial);
    assert_eq!(
        engine.inner.lock().failover_rate_policy,
        FailoverRatePolicy::Retime
    );
    assert_eq!(
        engine.preview_encode_resolution().requested,
        PreviewEncodeMode::Hardware
    );
    assert_eq!(engine.audio_meter.lock().preferred_device(), None);
    assert!(engine.inner.lock().retiring.is_none(), "no idle reload");
    assert!(statuses(&engine, &mut observer).await.is_empty());
}

#[tokio::test]
async fn g10_a_live_session_of_another_stream_is_not_touched() {
    let (engine, _, server) = setup();
    let mut peer = Peer::connect(&server).await;
    let id = peer.prepare().await;
    assert_eq!(
        peer.call("start", start_with(&id)).await["result"]["attempt_id"],
        id
    );
    let result = reload(
        &mut peer,
        flagged(
            &json!(NEVER_SEEN),
            json!({"bitrate": {"min_bitrate": 500, "max_bitrate": 4000}}),
        ),
    )
    .await;
    assert_eq!(result["live"], "not_live", "{result}");
    assert_eq!(live_max(&engine), 6000);
}

#[tokio::test]
async fn g10_a_quarantined_slot_records_only_the_preference_and_keeps_the_fence() {
    let mut pending = PendingStop::hold(true).await;
    let initial = pending.engine.cfg.lock().audio.backend;
    pending.expect_pending(0).await;
    pending.release.send(()).unwrap();
    terminal_edge(&pending.engine, &mut pending.observer).await;
    let result = reload(
        &mut pending.operator,
        flagged(
            &pending.id,
            json!({
                "bitrate": {"min_bitrate": 500, "max_bitrate": 4000},
                "audio": {"backend": wire(other(initial))}
            }),
        ),
    )
    .await;
    assert_eq!(result["live"], "next_only", "{result}");
    assert_eq!(
        result["applied"],
        json!({"audio": {"backend": wire(other(initial))}}),
        "{result}"
    );
    assert_eq!(pending.engine.cfg.lock().audio.backend, other(initial));
    assert!(pending.engine.inner.lock().retiring.is_some());
    assert_start_fenced(&mut pending.operator).await;
}

#[tokio::test]
async fn g10_a_retiring_stream_takes_only_the_backend_then_nothing_once_vacant() {
    let mut pending = PendingStop::hold(false).await;
    let initial = pending.engine.cfg.lock().audio.backend;
    pending.expect_pending(0).await;
    // A Stop already retired the session: the mixed payload saves the backend alone.
    let result = reload(
        &mut pending.operator,
        flagged(
            &pending.id,
            json!({
                "bitrate": {"min_bitrate": 500, "max_bitrate": 4000},
                "audio": {"backend": wire(other(initial))}
            }),
        ),
    )
    .await;
    assert_eq!(result["live"], "next_only", "{result}");
    assert_eq!(result.get("bitrate_control"), None, "{result}");
    assert_eq!(
        result["applied"],
        json!({"audio": {"backend": wire(other(initial))}})
    );
    assert_eq!(pending.engine.cfg.lock().audio.backend, other(initial));

    pending.release.send(()).unwrap();
    terminal_edge(&pending.engine, &mut pending.observer).await;
    let result = reload(
        &mut pending.operator,
        flagged(&pending.id, json!({"audio": {"backend": wire(initial)}})),
    )
    .await;
    assert_eq!(result["live"], "not_live", "{result}");
    assert_eq!(pending.engine.cfg.lock().audio.backend, other(initial));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g10_a_terminal_rebuild_window_takes_only_the_backend() {
    // The rebuild (build 2) fails; its safe harbor (build 3) is held, then fails.
    let (engine, server, gate) = gated_setup(3, &[2, 3]);
    let initial = engine.cfg.lock().audio.backend;
    let mut peer = Peer::connect(&server).await;
    let id = peer.prepare().await;
    assert_eq!(
        peer.call("start", start_with(&id)).await["result"]["attempt_id"],
        id
    );
    let (mut observer, _) = observe(&server).await;
    request_transition(&engine, TransitionKind::Suspend);
    entered(&gate).await;
    let result = reload(
        &mut peer,
        flagged(&id, json!({"audio": {"backend": wire(other(initial))}})),
    )
    .await;
    assert_eq!(result["live"], "next_only", "{result}");
    gate.release.send(()).unwrap();
    until_reaping(&engine, &mut observer, |frame| frame["vacant"] == true).await;
    let result = reload(
        &mut peer,
        flagged(&id, json!({"audio": {"backend": wire(initial)}})),
    )
    .await;
    assert_eq!(result["live"], "not_live", "{result}");
}

/// A terminal rebuild's restore slot owns the stream until its final backend
/// comparison: once the slot is reaped the identity has ended with it, so a flagged
/// reload at that boundary writes nothing and vacancy reports one backend.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g10_a_terminal_rebuild_ends_its_identity_with_the_final_restore() {
    // The rebuild (build 2) and its safe harbor (build 3) fail: a terminal exit.
    let (engine, server, _gate) = gated_setup(0, &[2, 3]);
    let initial = record_monitor(&engine);
    let mut peer = Peer::connect(&server).await;
    let id = peer.prepare().await;
    assert_eq!(
        peer.call("start", start_with(&id)).await["result"]["attempt_id"],
        id
    );
    let (mut observer, _) = observe(&server).await;
    let (entered, settled) = oneshot::channel();
    let (resume, held) = oneshot::channel();
    *engine.terminal_settled.lock() = Some((entered, held));
    request_transition(&engine, TransitionKind::Suspend);
    timeout(Duration::from_secs(5), settled)
        .await
        .unwrap()
        .unwrap();
    assert!(
        engine.inner.lock().retiring.is_none(),
        "the restore slot is reaped"
    );
    let late = reload(
        &mut peer,
        flagged(&id, json!({"audio": {"backend": wire(other(initial))}})),
    )
    .await;
    resume.send(()).unwrap();
    until_reaping(&engine, &mut observer, |frame| frame["vacant"] == true).await;
    let configured = engine.cfg.lock().audio.backend;
    assert_eq!(
        engine.monitor_backend(),
        Some(configured),
        "vacant with the monitor off the configured backend: {late}"
    );
    assert_eq!(
        engine.audio_meter.lock().configured_backend(),
        configured,
        "{late}"
    );
    assert_eq!(late["live"], "not_live", "{late}");
    assert_eq!(configured, initial);
}

#[tokio::test]
async fn g10_a_client_gone_before_the_reply_still_gets_all_or_nothing() {
    let (engine, _, server) = setup();
    let initial = engine.cfg.lock().audio.backend;
    let mut operator = Peer::connect(&server).await;
    let id = operator.prepare().await;
    assert_eq!(
        operator.call("start", start_with(&id)).await["result"]["attempt_id"],
        id
    );
    for (target, expected) in [
        (id.clone(), ReloadLive::Applied),
        (json!(NEVER_SEEN), ReloadLive::NotLive),
    ] {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        *engine.live_reload_barrier.lock() = Some((entered_tx, resume_rx, done_tx));
        let mut gone = Peer::connect(&server).await;
        gone.send(
            "reload-config",
            flagged(
                &target,
                json!({
                    "bitrate": {"min_bitrate": 500, "max_bitrate": 4000},
                    "audio": {"backend": wire(other(initial))}
                }),
            ),
        )
        .await;
        timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        drop(gone);
        resume_tx.send(()).unwrap();
        let live = timeout(Duration::from_secs(5), done_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(live, Some(expected));
    }
    assert_eq!(live_max(&engine), 4000, "the applied request was whole");
    assert_eq!(engine.cfg.lock().audio.backend, other(initial));
    assert!(engine.inner.lock().retiring.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g10_a_stop_at_the_old_bitrate_audio_boundary_waits_for_the_whole_section() {
    let (engine, _, server) = setup();
    let initial = engine.cfg.lock().audio.backend;
    let mut operator = Peer::connect(&server).await;
    let id = operator.prepare().await;
    assert_eq!(
        operator.call("start", start_with(&id)).await["result"]["attempt_id"],
        id
    );
    let params: ReloadConfigParams = serde_json::from_value(flagged(
        &id,
        json!({
            "bitrate": {"min_bitrate": 500, "max_bitrate": 4000},
            "audio": {"backend": wire(other(initial))}
        }),
    ))
    .unwrap();
    let (entering_tx, entering) = mpsc::channel();
    let (found_tx, found) = mpsc::channel();
    *engine.stop_lock_witness.lock() = Some(StopLockWitness {
        entering: entering_tx,
        found: found_tx,
    });
    let stopper = Arc::new(parking_lot::Mutex::new(None));
    let held = Arc::new(parking_lot::Mutex::new(None));
    let (slot, held_at_boundary, stopping, boundary) = (
        Arc::clone(&stopper),
        Arc::clone(&held),
        Arc::clone(&engine),
        Arc::clone(&engine),
    );
    let runtime = tokio::runtime::Handle::current();
    let result = engine
        .reload_config_with_commit_hooks(
            params,
            move || {
                // At the contested boundary, inside the section: wait until the Stop
                // has reached its own lock entry, then note whether `inner` is held.
                *slot.lock() = Some(std::thread::spawn(move || {
                    runtime.block_on(stopping.stop(None))
                }));
                entering
                    .recv_timeout(Duration::from_secs(5))
                    .expect("the Stop reached its lock entry");
                *held_at_boundary.lock() = Some(boundary.inner.try_lock().is_none());
            },
            std::future::ready(()),
        )
        .await
        .unwrap();
    // Commit order: Stop's first critical section saw every write of the section.
    let found = tokio::task::block_in_place(|| found.recv_timeout(Duration::from_secs(5)))
        .expect("the Stop took `inner`");
    assert_eq!(
        found,
        (other(initial), Some(4000)),
        "the encoder and backend writes precede the Stop's state change"
    );
    assert_eq!(
        *held.lock(),
        Some(true),
        "the section holds `inner` across the boundary"
    );
    assert_eq!(result.live, Some(ReloadLive::Applied), "{result:?}");
    let applied = serde_json::to_value(&result.applied).unwrap();
    assert_eq!(applied["bitrate"]["max_bitrate"], 4000, "{applied}");
    assert_eq!(
        applied["audio"]["backend"],
        wire(other(initial)),
        "{applied}"
    );
    assert_eq!(engine.cfg.lock().audio.backend, other(initial));
    let stop = stopper.lock().take().expect("the hook ran in the section");
    let stop = tokio::task::spawn_blocking(move || stop.join().unwrap())
        .await
        .unwrap();
    assert_eq!(stop.unwrap().state, StreamState::Idle);
    assert_end(&authority_view(&server).await, &id, "released", "client");
}

// ---- G12. Unflagged idle writes ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g12_unflagged_idle_writes_are_saved_without_revoking_vacancy() {
    let fixture = Fixture::new();
    let (engine, _) = test_engine(&fixture, AudioBackend::Alsa);
    fixture.open_with(&engine, |_| Ok(tone()));
    // RK3588's shipped preview descriptor on this host's build: its factory is not
    // installed, so the shipped default (hardware) would realize a named fallback,
    // while the saved software choice realizes software with no fallback.
    *engine.preview_capability_override.lock() =
        preview_capability(cerastream_hal::HardwareKind::Rk3588);
    engine.set_preview_publisher(tokio::sync::broadcast::channel(8).0);
    let engine = Arc::new(engine);
    let server = Server::new(engine.clone());
    let (mut observer, snapshot) = observe(&server).await;
    assert_view(&snapshot, "idle", None, true);
    let mut peer = Peer::connect(&server).await;
    let preview = reload(&mut peer, json!({"preview_encode": "software"})).await;
    assert_eq!(preview.get("live"), None, "{preview}");
    let resolution = engine.preview_encode_resolution();
    assert_eq!(resolution.requested, PreviewEncodeMode::Software);
    let meter = reload(&mut peer, json!({"audio": {"meter_device": "hw:1,0"}})).await;
    assert_eq!(meter.get("live"), None, "{meter}");
    assert_eq!(engine.audio_meter.lock().preferred_device(), Some("hw:1,0"));
    assert!(
        statuses(&engine, &mut observer).await.is_empty(),
        "an idle-safe write publishes no vacancy change"
    );
    assert_view(&authority_view(&server).await, "idle", None, true);
    // The next Start builds its graph from the saved preference.
    let launched = launch(
        &mut peer,
        json!({"device":"hw:4,0","backend":"alsa","codec":"opus"}),
        FIRST,
    )
    .await;
    started(&launched);
    let built = engine
        .inner
        .lock()
        .session
        .as_ref()
        .expect("a built graph")
        .preview_encode
        .requested;
    assert_eq!(
        built,
        PreviewEncodeMode::Software,
        "the graph records the saved preference"
    );
    // The realized branch: the spliced encoder element itself, not the request.
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a built graph");
    let realized = session
        .preview_encoder_realized()
        .expect("the preview branch was spliced");
    assert_eq!(realized.mode, PreviewEncodeMode::Software, "{realized:?}");
    assert_eq!(
        realized.selected_element.as_deref(),
        Some("mpph264enc"),
        "{realized:?}"
    );
    assert_eq!(realized.realized_element, "x264enc", "{realized:?}");
    assert_eq!(
        realized.fallback_reason, None,
        "the saved software choice, not the default's fallback: {realized:?}"
    );
    let encoder = session
        .pipeline
        .by_name("preview_enc")
        .expect("the preview encoder is in the graph");
    assert_eq!(encoder.factory().expect("a factory").name(), "x264enc");
}

/// A flagged reload on a passthrough graph applies no bitrate bounds, so its
/// `applied` claims none; the unflagged reply keeps today's echo.
#[tokio::test]
async fn g10_a_flagged_passthrough_reload_claims_no_bitrate() {
    let engine = started_passthrough_engine().await;
    let stream = engine
        .inner
        .lock()
        .current_stream()
        .expect("a legacy identity")
        .0;
    let bitrate = json!({"min_bitrate": 500, "max_bitrate": 4000});
    let reload = |request: Value| {
        let engine = &engine;
        async move {
            let params: ReloadConfigParams = serde_json::from_value(request).unwrap();
            serde_json::to_value(engine.reload_config_impl(params).await.unwrap()).unwrap()
        }
    };
    let live = reload(flagged(
        &json!(stream),
        json!({"bitrate": bitrate, "failover_rate_policy": "adapt"}),
    ))
    .await;
    assert_eq!(
        live,
        json!({
            "live": "applied",
            "applied": {"failover_rate_policy": "adapt"},
            "bitrate_control": "source-fixed",
            "reason": "passthrough"
        }),
        "the bounds were not applied, so they are not claimed"
    );
    let legacy = reload(json!({"bitrate": bitrate})).await;
    assert_eq!(
        legacy,
        json!({
            "applied": {"bitrate": bitrate},
            "bitrate_control": "source-fixed",
            "reason": "passthrough"
        }),
        "the unflagged reply is unchanged"
    );
}

// ---- G13. Policy and settings behind a rebuild ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g13_policy_and_settings_reply_while_a_rebuild_is_held() {
    let (engine, server, gate) = gated_setup(2, &[]);
    let initial = engine.cfg.lock().audio.backend;
    let mut peer = Peer::connect(&server).await;
    let id = peer.prepare().await;
    assert_eq!(
        peer.call("start", start_with(&id)).await["result"]["attempt_id"],
        id
    );
    let (mut observer, _) = observe(&server).await;
    request_transition(&engine, TransitionKind::Suspend);
    entered(&gate).await;
    // The old session is already retired: a request that waited for the lifecycle
    // lock behind this held rebuild would now exceed its budget and fail.
    engine.change_deadlines.lock().teardown_ms = 1;

    // Both reply while the rebuild is still held past the teardown budget.
    let policy = reload(&mut peer, json!({"failover_rate_policy": "adapt"})).await;
    assert_eq!(policy.get("live"), None, "{policy}");
    let settings = reload(
        &mut peer,
        flagged(&id, json!({"audio": {"backend": wire(other(initial))}})),
    )
    .await;
    assert_eq!(settings["live"], "next_only", "{settings}");

    gate.release.send(()).unwrap();
    let rebuilt = until(&mut observer, |frame| frame["session_seq"].is_u64()).await;
    assert_view(&rebuilt, "streaming", Some(&id), false);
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
    assert_eq!(engine.cfg.lock().audio.backend, other(initial));
}

// ---- G14. Rebuilt cap and idle backend ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g14_a_rebuilt_stream_takes_the_reloaded_cap() {
    let (engine, server, _gate) = gated_setup(0, &[]);
    let mut peer = Peer::connect(&server).await;
    let id = peer.prepare().await;
    assert_eq!(
        peer.call("start", start_with(&id)).await["result"]["attempt_id"],
        id
    );
    let (mut observer, _) = observe(&server).await;
    request_transition(&engine, TransitionKind::Suspend);
    until(&mut observer, |frame| frame["session_seq"].is_u64()).await;
    assert_eq!(
        live_max(&engine),
        6000,
        "the rebuild used the projected cap"
    );

    let result = reload(
        &mut peer,
        flagged(
            &id,
            json!({"bitrate": {"min_bitrate": 500, "max_bitrate": 4000}}),
        ),
    )
    .await;
    assert_eq!(result["live"], "applied", "{result}");
    assert_eq!(result["bitrate_control"], "encoder", "{result}");
    assert_eq!(live_max(&engine), 4000);
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    assert_eq!(
        encoder_bitrate_kbps(
            session.encoder.as_ref().unwrap(),
            session.bitrate_property,
            session.bitrate_unit
        ),
        4000
    );
}

#[tokio::test]
async fn g14_an_ordinary_stop_restores_the_backend_saved_during_retirement() {
    let mut pending = PendingStop::hold(false).await;
    let initial = record_monitor(&pending.engine);
    pending.expect_pending(0).await;
    let result = reload(
        &mut pending.operator,
        flagged(
            &pending.id,
            json!({"audio": {"backend": wire(other(initial))}}),
        ),
    )
    .await;
    assert_eq!(result["live"], "next_only", "{result}");
    pending.release.send(()).unwrap();
    let idle = terminal_edge(&pending.engine, &mut pending.observer).await;
    assert_status(&idle, "idle", None, false);
    assert_eq!(pending.engine.monitor_backend(), Some(other(initial)));
    assert_eq!(
        pending.engine.audio_meter.lock().configured_backend(),
        other(initial)
    );
}

/// The one-shot restores re-read the preference until it is stable: a newer
/// preference, then a change back, then a same-value repeat, take three passes.
/// Each pass is held inside its native restart: `inner` is free there, so the
/// meter tick (registry, meter, then `inner`) progresses and a reload commits.
async fn recheck_three_passes(
    engine: &Arc<Engine>,
    server: &Server,
    stream: &Value,
    first: AudioBackend,
    gates: &[NativeGate],
    mut observe_pass: impl FnMut(usize),
) {
    let mut peer = Peer::connect(server).await;
    for (index, (gate, written)) in gates.iter().zip([other(first), first, first]).enumerate() {
        wait_native(gate);
        observe_pass(index);
        assert!(
            engine.inner.try_lock().is_some(),
            "the native restore runs without `inner`"
        );
        let ticking = Arc::clone(engine);
        timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || ticking.audio_meter_tick()),
        )
        .await
        .expect("the meter tick must progress during the native restore")
        .unwrap();
        let write = reload(
            &mut peer,
            flagged(stream, json!({"audio": {"backend": wire(written)}})),
        )
        .await;
        assert_eq!(write["live"], "next_only", "{write}");
        gate.1.send(()).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g14_a_legacy_stop_rechecks_the_backend_until_it_is_stable() {
    let (engine, _, server) = setup();
    let initial = engine.cfg.lock().audio.backend;
    let gates = gate_native_restores(&engine, [initial, other(initial), initial]);
    let mut operator = Peer::connect(&server).await;
    let started = operator
        .call("start", moved_backend_start(other(initial)))
        .await;
    assert_eq!(started["result"]["state"], "streaming", "{started}");
    assert_eq!(engine.monitor_backend(), Some(other(initial)));
    let id = view(&server).await["stream_id"].clone();
    assert!(id.is_string(), "a legacy Start has an engine id");
    operator
        .send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    recheck_three_passes(&engine, &server, &id, initial, &gates, |_| {}).await;
    let stop = operator.next().await;
    assert_eq!(stop["result"]["outcome"], "released", "{stop}");
    assert_eq!(engine.restore_passes.load(Ordering::SeqCst), 3);
    assert_eq!(engine.monitor_backend(), Some(initial));
    assert_eq!(engine.audio_meter.lock().configured_backend(), initial);
    let idle = authority_view(&server).await;
    assert_view(&idle, "idle", None, true);
    assert_end(&idle, &id, "released", "operator");
    let late = reload(
        &mut operator,
        flagged(&id, json!({"audio": {"backend": wire(other(initial))}})),
    )
    .await;
    assert_eq!(late["live"], "not_live", "{late}");
    assert_eq!(engine.cfg.lock().audio.backend, initial);
}

/// A legacy stream whose own backend differs from the saved one, stopped by its
/// operator: restore 1 is held inside its native call, a reload has moved the
/// saved backend (so the pass that takes restore 1's result schedules restore
/// 2), and no pass runs.
struct HeldRestore {
    engine: Arc<Engine>,
    _server: Server,
    monitor: Arc<GatedMonitor>,
    gates: Vec<NativeGate>,
    initial: AudioBackend,
    id: Value,
    operator: Peer,
    peer: Peer,
}

async fn hold_restore_one() -> HeldRestore {
    let (engine, _, server) = setup();
    let initial = engine.cfg.lock().audio.backend;
    let (monitor, gates) = gated_monitor(&engine, [initial, other(initial), initial]);
    let mut operator = Peer::connect(&server).await;
    let started = operator
        .call("start", moved_backend_start(other(initial)))
        .await;
    assert_eq!(started["result"]["state"], "streaming", "{started}");
    let id = view(&server).await["stream_id"].clone();
    operator
        .send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    wait_native(&gates[0]);
    let mut peer = Peer::connect(&server).await;
    let write = reload(
        &mut peer,
        flagged(&id, json!({"audio": {"backend": wire(other(initial))}})),
    )
    .await;
    assert_eq!(write["live"], "next_only", "{write}");
    timeout(Duration::from_secs(5), engine.runner.quiet())
        .await
        .expect("no pass runs while restore 1 is held");
    HeldRestore {
        engine,
        _server: server,
        monitor,
        gates,
        initial,
        id,
        operator,
        peer,
    }
}

type NativeGateWatcher = std::thread::JoinHandle<Result<(), mpsc::RecvTimeoutError>>;

/// Which comes first: restore 2's own `record` (sent as `label`) or its native
/// gate entry. The recorder can be rearmed for a second decision while the same
/// native gate is still held.
fn race_restore_two(
    gates: &mut Vec<NativeGate>,
    record: &parking_lot::Mutex<Option<mpsc::Sender<()>>>,
    label: &'static str,
) -> (
    mpsc::Receiver<&'static str>,
    NativeGateWatcher,
    mpsc::Sender<()>,
    mpsc::Sender<()>,
) {
    let (first_tx, first) = mpsc::channel();
    let (recorded_tx, recorded) = mpsc::channel();
    *record.lock() = Some(recorded_tx.clone());
    let forward = first_tx.clone();
    std::thread::spawn(move || {
        while recorded.recv_timeout(Duration::from_secs(10)).is_ok() {
            if forward.send(label).is_err() {
                break;
            }
        }
    });
    let (entered, resume) = gates.remove(1);
    let gate = std::thread::spawn(move || {
        let entry = entered.recv_timeout(Duration::from_secs(10));
        if entry.is_ok() {
            let _ = first_tx.send("gate");
        }
        entry
    });
    (first, gate, resume, recorded_tx)
}

/// Once restore 2 entered its gate: restore 3 is owed (the saved backend moves
/// back), restore 2 and 3 run, and the Stop is released at the initial backend.
async fn finish_restores(mut held: HeldRestore, resume: mpsc::Sender<()>) {
    let write = reload(
        &mut held.peer,
        flagged(&held.id, json!({"audio": {"backend": wire(held.initial)}})),
    )
    .await;
    assert_eq!(write["live"], "next_only", "{write}");
    resume.send(()).unwrap();
    wait_native(&held.gates[1]);
    held.gates[1].1.send(()).unwrap();
    let stop = held.operator.next().await;
    assert_eq!(stop["result"]["outcome"], "released", "{stop}");
    assert_eq!(held.engine.monitor_backend(), Some(held.initial));
}

/// Opus finding 2 (round 6): the pass that takes restore 1's result schedules
/// restore 2, and a kick lands while that pass still runs. Restore 2 waits for
/// the runner to go quiet: it records the wait before any native gate entry,
/// never enters its gate while the owed re-run is parked at its start (counted
/// inside the native call), and runs with `inner` free after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g14_a_restore_a_pass_scheduled_waits_for_the_pass_and_its_re_run() {
    let bound = Duration::from_secs(5);
    let mut held = hold_restore_one().await;
    let engine = Arc::clone(&held.engine);
    let seams = &engine.runner.seams;
    let (first, gate, resume, record) =
        race_restore_two(&mut held.gates, &seams.quiet_waiting, "waits");
    let (step0_tx, step0) = mpsc::channel();
    let (step0_go, step0_held) = mpsc::channel();
    *seams.after_step0.lock() = Some((step0_tx, step0_held));
    let (kick_tx, kicking) = mpsc::channel();
    let (kick_go, kick_held) = mpsc::channel();
    *seams.before_completion_kick.lock() = Some((kick_tx, kick_held));
    held.gates[0].1.send(()).unwrap();
    tokio::task::block_in_place(|| kicking.recv_timeout(bound))
        .expect("restore 1 stored its result; its kick is held");
    engine.runner.kick();
    tokio::task::block_in_place(|| step0.recv_timeout(bound))
        .expect("the pass that took restore 1's result");
    let event = tokio::task::block_in_place(|| first.recv_timeout(bound)).expect("restore 2");
    assert_eq!(
        event, "waits",
        "restore 2 entered its native gate while the pass that scheduled it was running"
    );

    engine.runner.kick();
    let (start_tx, start) = mpsc::channel();
    let (start_go, start_held) = mpsc::channel();
    *seams.pass_start.lock() = Some((start_tx, start_held));
    let (checked_tx, checked) = tokio::sync::oneshot::channel();
    let (check_go, check_held) = tokio::sync::oneshot::channel();
    *seams.between_quiet_reads.lock() = Some((checked_tx, check_held));
    *seams.quiet_waiting.lock() = Some(record);

    // Settle the completion while the first pass still owes its re-run. That
    // wakes restore 2 with no kick owed; hold its state read until the re-run is running.
    kick_go.send(()).unwrap();
    timeout(bound, checked)
        .await
        .expect("restore 2 re-checks quiet after the completion settles")
        .unwrap();
    step0_go.send(()).unwrap();
    tokio::task::block_in_place(|| start.recv_timeout(bound)).expect("the owed re-run");
    check_go.send(()).unwrap();
    let event = tokio::task::block_in_place(|| first.recv_timeout(bound))
        .expect("restore 2's decision while the owed re-run is parked");
    assert_eq!(
        event, "waits",
        "restore 2 entered its native gate while the owed re-run was parked"
    );
    assert_eq!(
        held.monitor.entered.load(Ordering::SeqCst),
        1,
        "restore 2 entered its native gate while the owed re-run was parked"
    );
    start_go.send(()).unwrap();
    tokio::task::block_in_place(|| gate.join())
        .unwrap()
        .expect("restore 2 ran once the runner was quiet");
    assert!(
        engine.inner.try_lock().is_some(),
        "the native restore runs without `inner`"
    );
    finish_restores(held, resume).await;
}

/// GPT medium (round-7 review), the runner's handoff: pass A leaves the runner
/// idle and is held right after that handoff; restore 1's completion then starts
/// pass B, which registers itself and is held at its start; A then exits. B
/// takes restore 1's result and schedules restore 2. A's exit never clears B's
/// marker, so restore 2 still waits for B: it records its wait before any native
/// gate entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g14_a_restore_keeps_its_wait_across_a_runner_handoff() {
    let bound = Duration::from_secs(5);
    let mut held = hold_restore_one().await;
    let engine = Arc::clone(&held.engine);
    let seams = &engine.runner.seams;
    let (handoff_tx, handoff) = mpsc::channel();
    let (handoff_go, handoff_held) = mpsc::channel();
    *seams.after_handoff.lock() = Some((handoff_tx, handoff_held));
    engine.runner.kick();
    tokio::task::block_in_place(|| handoff.recv_timeout(bound))
        .expect("pass A left the runner idle");
    let (start_tx, start) = mpsc::channel();
    let (start_go, start_held) = mpsc::channel();
    *seams.pass_start.lock() = Some((start_tx, start_held));
    held.gates[0].1.send(()).unwrap();
    tokio::task::block_in_place(|| start.recv_timeout(bound))
        .expect("restore 1's completion started pass B");
    let (exit_tx, exit) = mpsc::channel();
    *seams.pass_exit.lock() = Some(exit_tx);
    handoff_go.send(()).unwrap();
    tokio::task::block_in_place(|| exit.recv_timeout(bound)).expect("pass A exited");
    let (first, gate, resume, _record) =
        race_restore_two(&mut held.gates, &seams.restore_waits, "waits");
    let (step0_tx, step0) = mpsc::channel();
    let (step0_go, step0_held) = mpsc::channel();
    *seams.after_step0.lock() = Some((step0_tx, step0_held));
    start_go.send(()).unwrap();
    tokio::task::block_in_place(|| step0.recv_timeout(bound))
        .expect("pass B took restore 1's result");
    let event = tokio::task::block_in_place(|| first.recv_timeout(bound)).expect("restore 2");
    assert_eq!(
        event, "waits",
        "restore 2 entered its native gate while pass B, which scheduled it, was running"
    );
    step0_go.send(()).unwrap();
    tokio::task::block_in_place(|| gate.join())
        .unwrap()
        .expect("restore 2 ran once the runner was quiet");
    finish_restores(held, resume).await;
}

/// GPT medium (round-7 review), the completion window: restore 1's result is
/// visible before its completion kick lands. A pass started by another kick
/// takes that result and schedules restore 2, and the runner goes idle while the
/// completion's kick is still owed. Quiet counts that kick: restore 2 is held by
/// it (recorded) before any native gate entry, and runs once the kick's own
/// pass has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g14_a_restore_waits_for_a_completion_kick_still_owed() {
    let bound = Duration::from_secs(5);
    let mut held = hold_restore_one().await;
    let engine = Arc::clone(&held.engine);
    let seams = &engine.runner.seams;
    let (kick_tx, kicking) = mpsc::channel();
    let (kick_go, kick_held) = mpsc::channel();
    *seams.before_completion_kick.lock() = Some((kick_tx, kick_held));
    held.gates[0].1.send(()).unwrap();
    tokio::task::block_in_place(|| kicking.recv_timeout(bound))
        .expect("restore 1 stored its result; its kick is held");
    let (first, gate, resume, _record) =
        race_restore_two(&mut held.gates, &seams.quiet_held, "held");
    engine.runner.kick();
    let event = tokio::task::block_in_place(|| first.recv_timeout(bound)).expect("restore 2");
    assert_eq!(
        event, "held",
        "restore 2 entered its native gate while restore 1's completion kick was still owed"
    );
    kick_go.send(()).unwrap();
    tokio::task::block_in_place(|| gate.join())
        .unwrap()
        .expect("restore 2 ran once the owed kick's pass ended");
    finish_restores(held, resume).await;
}

/// GPT HIGH (round-7 review), shutdown: a targeted Stop has replied `retiring`
/// while its retained stream hands back audio. The pass that took restore 1's
/// result scheduled restore 2 and left the runner idle; a later kick queued pass
/// B, whose job has not started, and restore 2 waits for it. Restore 1's
/// completion has landed its kick and dropped its count, so only the close can
/// wake restore 2 (round 9: no late `settled` wake). Shutdown closes the runner
/// before B runs: the close wakes restore 2, which runs, so the retained end is
/// published `released` and shutdown completes. (M8 covers a running pass only.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g14_shutdown_wakes_a_restore_waiting_on_a_pass_that_never_starts() {
    let bound = Duration::from_secs(5);
    let mut held = hold_restore_one().await;
    let engine = Arc::clone(&held.engine);
    let seams = &engine.runner.seams;
    let record = engine
        .inner
        .lock()
        .retiring
        .as_ref()
        .and_then(|slot| slot.retained_record().cloned())
        .expect("L's slot holds its identity");
    let (settled_tx, settled) = mpsc::channel();
    *seams.completion_settled.lock() = Some(settled_tx);
    let (quiet_entered, at_quiet) = tokio::sync::oneshot::channel();
    let (quiet_go, quiet_held) = tokio::sync::oneshot::channel();
    *seams.before_quiet.lock() = Some((quiet_entered, quiet_held));
    let (exit_tx, exit) = mpsc::channel();
    *seams.pass_exit.lock() = Some(exit_tx);
    held.gates[0].1.send(()).unwrap();
    timeout(bound, at_quiet)
        .await
        .expect("a pass took restore 1's result and scheduled restore 2")
        .unwrap();
    tokio::task::block_in_place(|| exit.recv_timeout(bound)).expect("that pass exited");
    tokio::task::block_in_place(|| settled.recv_timeout(bound))
        .expect("restore 1's completion landed its kick and dropped its count");
    let (job_tx, job) = mpsc::channel();
    let (job_go, job_held) = mpsc::channel();
    *seams.job_start.lock() = Some((job_tx, job_held));
    engine.runner.kick();
    tokio::task::block_in_place(|| job.recv_timeout(bound)).expect("pass B is queued");
    let (waiting_tx, waiting) = mpsc::channel();
    *seams.quiet_waiting.lock() = Some(waiting_tx);
    quiet_go.send(()).unwrap();
    tokio::task::block_in_place(|| waiting.recv_timeout(bound))
        .expect("restore 2 waits for the queued pass");
    let stop = held
        .operator
        .next_with_timeout(Duration::from_secs(10))
        .await;
    assert_eq!(stop["result"]["outcome"], "retiring", "{stop}");
    assert_eq!(held.monitor.entered.load(Ordering::SeqCst), 1);

    let shutdown = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move { engine.shutdown().await }
    });
    tokio::task::block_in_place(|| held.gates[1].0.recv_timeout(bound))
        .expect("closing the runner never woke restore 2: shutdown is stranded");
    held.gates[1].1.send(()).unwrap();
    timeout(bound, shutdown)
        .await
        .expect("shutdown completed once restore 2 ran")
        .unwrap();
    assert_eq!(
        record.published(),
        Some(cerastream_ipc::events::StopOutcome::Released),
        "shutdown returned without L's end published released"
    );
    job_go.send(()).unwrap();
}

/// GPT medium (round-7 review), one completion seen by both quiet reads:
/// restore 1's result is stored with its kick held; another kick's pass takes
/// the result, schedules restore 2 and exits. Restore 2 makes its first quiet
/// read and is held before its second; meanwhile the held kick lands, queueing
/// pass B (held at its start), and the owed count drops to zero. The two reads
/// are one quiet point: restore 2 waits for B, recorded before any native gate
/// entry. (M82 covers a count still owed when it is read.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g14_a_restore_reads_one_quiet_point_across_a_completion_kick() {
    let bound = Duration::from_secs(5);
    let mut held = hold_restore_one().await;
    let engine = Arc::clone(&held.engine);
    let seams = &engine.runner.seams;
    let (kick_tx, kicking) = mpsc::channel();
    let (kick_go, kick_held) = mpsc::channel();
    *seams.before_completion_kick.lock() = Some((kick_tx, kick_held));
    held.gates[0].1.send(()).unwrap();
    tokio::task::block_in_place(|| kicking.recv_timeout(bound))
        .expect("restore 1 stored its result; its kick is held");
    let (quiet_entered, at_quiet) = tokio::sync::oneshot::channel();
    let (quiet_go, quiet_held) = tokio::sync::oneshot::channel();
    *seams.before_quiet.lock() = Some((quiet_entered, quiet_held));
    let (exit_tx, exit) = mpsc::channel();
    *seams.pass_exit.lock() = Some(exit_tx);
    engine.runner.kick();
    timeout(bound, at_quiet)
        .await
        .expect("a pass took restore 1's result and scheduled restore 2")
        .unwrap();
    tokio::task::block_in_place(|| exit.recv_timeout(bound))
        .expect("that pass exited: the runner is idle");
    let (between_entered, between) = tokio::sync::oneshot::channel();
    let (between_go, between_held) = tokio::sync::oneshot::channel();
    *seams.between_quiet_reads.lock() = Some((between_entered, between_held));
    quiet_go.send(()).unwrap();
    timeout(bound, between)
        .await
        .expect("restore 2 made its first quiet read")
        .unwrap();
    let (start_tx, start) = mpsc::channel();
    let (start_go, start_held) = mpsc::channel();
    *seams.pass_start.lock() = Some((start_tx, start_held));
    let (settled_tx, settled) = mpsc::channel();
    *seams.completion_settled.lock() = Some(settled_tx);
    kick_go.send(()).unwrap();
    tokio::task::block_in_place(|| start.recv_timeout(bound)).expect("the owed kick queued pass B");
    tokio::task::block_in_place(|| settled.recv_timeout(bound))
        .expect("the owed count dropped to zero");
    let (first, gate, resume, _record) =
        race_restore_two(&mut held.gates, &seams.quiet_waiting, "waits");
    between_go.send(()).unwrap();
    let event = tokio::task::block_in_place(|| first.recv_timeout(bound)).expect("restore 2");
    assert_eq!(
        event, "waits",
        "restore 2 started on two reads that straddled its completion's kick"
    );
    assert_eq!(
        held.monitor.entered.load(Ordering::SeqCst),
        1,
        "restore 2 entered its native gate while pass B was held"
    );
    start_go.send(()).unwrap();
    tokio::task::block_in_place(|| gate.join())
        .unwrap()
        .expect("restore 2 ran once pass B had ended");
    finish_restores(held, resume).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g14_a_failed_operator_launch_rechecks_the_backend_until_it_is_stable() {
    let (engine, server, _gate) = gated_setup(0, &[1]);
    let initial = engine.cfg.lock().audio.backend;
    let gates = gate_native_restores(&engine, [initial, other(initial), initial]);
    let (mut observer, _) = observe(&server).await;
    let mut operator = Peer::connect(&server).await;
    operator
        .send("start", moved_backend_start(other(initial)))
        .await;
    let starting = until(&mut observer, |frame| frame["state"] == "starting").await;
    let id = starting["stream_id"].clone();
    assert!(id.is_string(), "{starting}");
    let bound = 2 * crate::engine::CHANGE_CONFIG_WORST_CASE_BOUND_MS;
    let mut first_at = 0;
    let mut watchdog = None;
    recheck_three_passes(&engine, &server, &id, initial, &gates, |pass| match pass {
        0 => {
            first_at = engine.now_ms();
            // Ensure completion lands on a later millisecond than the first hold.
            while engine.now_ms() == first_at {
                std::hint::spin_loop();
            }
            watchdog = Some((
                engine.watchdog_healthy_at(first_at + bound + 1),
                false,
                false,
            ));
        }
        1 => {
            let checks = watchdog.as_mut().expect("observed the first restore");
            checks.1 = engine.watchdog_healthy_at(first_at + bound + 1);
            checks.2 = engine.watchdog_healthy_at(engine.now_ms() + bound + 1);
        }
        _ => {}
    })
    .await;
    let start = operator.next().await;
    assert!(start.get("error").is_some(), "{start}");
    assert_eq!(engine.restore_passes.load(Ordering::SeqCst), 3);
    assert_eq!(engine.monitor_backend(), Some(initial));
    assert_eq!(engine.audio_meter.lock().configured_backend(), initial);
    let idle = authority_view(&server).await;
    assert_view(&idle, "idle", None, true);
    assert_end(&idle, &id, "released", "engine");
    assert_eq!(
        watchdog.expect("observed the restore passes"),
        (false, true, false),
        "(first pass stalled, completed pass renews, second pass stalled)"
    );
}
