//! A live change goes on with the stream's connection. Closing it costs every viewer what
//! the receiver has not played yet.

use super::*;
use crate::engine::audio_delay_tests::harness::PipelineStop;
use crate::engine::authority::CutIn;
use crate::engine::SessionMode;
use cerastream_core::config::RelayProtocol;
use cerastream_ipc::events::{StopCause, TransitionKind};
use cerastream_ipc::messages::StopParams;
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::{Condvar, Mutex};
use std::sync::atomic::AtomicBool;

#[path = "kept_link/continuity.rs"]
mod continuity;
#[path = "kept_link/outage.rs"]
pub(in crate::engine) mod outage;
#[path = "kept_link/timeline.rs"]
mod timeline;

const BOUND: Duration = Duration::from_secs(20);

#[path = "kept_link/delivery.rs"]
pub(in crate::engine) mod delivery;
#[derive(Default)]
struct Got {
    bytes: Vec<u8>,
    arrivals: Option<Vec<(Instant, usize)>>,
    events: Vec<Instant>,
    callers: Vec<&'static str>,
}

/// An SRT listener on loopback, with every byte and every connection it got. `srtsrc` can
/// hang if it is stopped just as it starts to listen. So it does not listen again once the
/// caller has left, and stopping it has a time limit.
pub(in crate::engine) struct Receiver {
    _pipeline: PipelineStop,
    pub(in crate::engine) port: u16,
    got: Arc<(Mutex<Got>, Condvar)>,
}

impl Receiver {
    pub(in crate::engine) fn listen() -> Self {
        gst::init().unwrap();
        let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let pipeline = gst::parse::launch(&format!(
            "srtsrc name=srt uri=srt://127.0.0.1:{port}?mode=listener latency=200 \
             wait-for-connection=false ! appsink name=out sync=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let got = Arc::<(Mutex<Got>, Condvar)>::default();
        for event in ["caller-added", "caller-removed"] {
            let got = Arc::clone(&got);
            pipeline
                .by_name("srt")
                .unwrap()
                .connect(event, false, move |_| {
                    let time = Instant::now();
                    {
                        let mut log = got.0.lock();
                        log.callers.push(event);
                        log.events.push(time);
                    }
                    got.1.notify_all();
                    None
                });
        }
        let heard = Arc::clone(&got);
        let out = pipeline.by_name("out").unwrap();
        out.downcast::<gstreamer_app::AppSink>()
            .unwrap()
            .set_callbacks(
                gstreamer_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        let buffer = sample.buffer().unwrap().map_readable().unwrap();
                        {
                            let mut got = heard.0.lock();
                            got.bytes.extend_from_slice(&buffer);
                            let end = got.bytes.len();
                            if let Some(rows) = &mut got.arrivals {
                                rows.push((Instant::now(), end));
                            }
                        }
                        heard.1.notify_all();
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
        pipeline.set_state(gst::State::Playing).unwrap();
        Self {
            _pipeline: PipelineStop(pipeline),
            port,
            got,
        }
    }

    fn wait(&self, mut enough: impl FnMut(&Got) -> bool) -> bool {
        let mut got = self.got.0.lock();
        let late = Instant::now() + BOUND;
        !self
            .got
            .1
            .wait_while_until(&mut got, |got| !enough(got), late)
            .timed_out()
    }

    /// Match fresh mux output, not bytes still arriving from the previous graph.
    pub(in crate::engine) fn expect_program(&self, engine: &Engine) {
        let from = self.got.0.lock().bytes.len();
        let sent = tap(engine);
        assert!(self.wait(|got| {
            let sent = sent.lock();
            sent.len() >= 188 * 7 && position(&got.bytes[from..], &sent[..188 * 7]).is_some()
        }));
        let got = self.got.0.lock();
        assert_eq!(got.callers, ["caller-added"]);
        eprintln!("SRT: {:?}, {} bytes", got.callers, got.bytes.len());
    }

    pub(in crate::engine) fn expect_closed(&self) {
        assert!(self.wait(|got| got.callers == ["caller-added", "caller-removed"]));
    }

    pub(in crate::engine) fn expect_bytes(&self, recording: &[u8]) {
        assert!(self.wait(|got| got.bytes.len() >= recording.len()));
        assert_eq!(self.got.0.lock().bytes, recording);
    }
}

fn tap(engine: &Engine) -> Arc<Mutex<Vec<u8>>> {
    let sink = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .program_sink
        .clone();
    attach(&sink, usize::MAX).0
}

fn attach(sink: &gst::Element, limit: usize) -> (Arc<Mutex<Vec<u8>>>, gst::Pad, gst::PadProbeId) {
    let sent = Arc::<Mutex<Vec<u8>>>::default();
    let tapped = Arc::clone(&sent);
    let media = gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST;
    let pad = sink.static_pad("sink").unwrap();
    let probe = pad
        .add_probe(media, move |_, info| {
            let mut sent = tapped.lock();
            let mut keep = |buffer: &gst::BufferRef| {
                let bytes = buffer.map_readable().unwrap();
                let keep = bytes.len().min(limit - sent.len());
                sent.extend_from_slice(&bytes[..keep]);
            };
            match &info.data {
                Some(gst::PadProbeData::Buffer(buffer)) => keep(buffer),
                Some(gst::PadProbeData::BufferList(list)) => list.iter().for_each(keep),
                _ => {}
            }
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    (sent, pad, probe)
}

fn position(bytes: &[u8], part: &[u8]) -> Option<usize> {
    bytes.windows(part.len()).position(|window| window == part)
}

/// Before, the engine closed the connection and dialled again: the receiver threw away what
/// it had not played, and the new picture waited for the new connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_size_change_keeps_the_connection_and_loses_nothing() {
    let receiver = Receiver::listen();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let mut params = start_params();
    params.srt.port = receiver.port;
    params.resolution = Some("1280x720".into());
    params.audio = Some(serde_json::from_value(serde_json::json!({"mode": "none"})).unwrap());
    engine.start(params).await.unwrap();
    let old = tap(&engine);
    // One whole latency of the old picture is under way when the size changes.
    assert!(receiver.wait(|_| old.lock().len() > 40 * 188 * 7));
    engine.known_good_tick();

    let larger = ChangeConfigParams {
        resolution: Some("1920x1080".into()),
        ..Default::default()
    };
    let change = engine.change_config(larger).await.unwrap();
    assert_eq!(change.phase, ConfigChangePhase::Applied, "{change:?}");
    let new = tap(&engine);
    let old = std::mem::take(&mut *old.lock());
    let (head, last) = (&old[..188 * 7], &old[old.len() - 188 * 7..]);
    let arrived = receiver.wait(|got| {
        let new = new.lock();
        new.len() >= 188 * 7 && position(&got.bytes, &new[..188 * 7]).is_some()
    });
    assert!(arrived, "the new picture never arrived");

    {
        let got = receiver.got.0.lock();
        assert_eq!(got.callers, ["caller-added"], "the engine dialled again");
        let start = position(&got.bytes, head).expect("the old picture arrived");
        assert!(
            position(&got.bytes, last).is_some(),
            "the end of the old picture is missing"
        );
        assert!(
            got.bytes[start..].starts_with(&old),
            "the old picture has a hole"
        );
    }
    engine.stop(None).await.unwrap();
    assert!(
        receiver.wait(|got| got.callers == ["caller-added", "caller-removed"]),
        "Stop closes the connection"
    );
}

/// One session's own connection, writing what happens to it to a log all of them share.
struct Wire {
    refusal: i32,
    id: usize,
    up: AtomicBool,
    /// The network below every connection. Without it no dial succeeds, and a connection that
    /// is used is lost for good.
    uplink: Arc<AtomicBool>,
    lost: AtomicBool,
    log: Log,
}

pub(in crate::engine) type Log = Arc<Mutex<Vec<String>>>;

impl Wire {
    fn note(&self, what: &str) {
        self.log.lock().push(format!("{what} {}", self.id));
    }
}

impl Transport for Wire {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        self.note("dial");
        if !self.uplink.load(Ordering::SeqCst) {
            return Err(TransportError::Connect(self.refusal));
        }
        self.lost.store(false, Ordering::SeqCst);
        self.up.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        self.stats().map(|_| payload.len())
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        if !self.uplink.load(Ordering::SeqCst) {
            self.lost.store(true, Ordering::SeqCst);
        }
        if self.up.load(Ordering::SeqCst) && !self.lost.load(Ordering::SeqCst) {
            Ok(TransportStats::default())
        } else {
            Err(TransportError::NotConnected)
        }
    }
    fn set_input_rate_floor(&self, kbps: u32) {
        if kbps == 0 {
            self.note("unpaced");
        }
    }
    fn stop(&self) {
        if self.up.swap(false, Ordering::SeqCst) {
            self.note("close");
        }
    }
}

/// How a graph differs from the one the stream started with, or why it is refused.
type Graph = Arc<dyn Fn(&mut Session) -> Result<(), EngineError> + Send + Sync>;

fn plain() -> Graph {
    Arc::new(|_| Ok(()))
}

fn frozen() -> Graph {
    Arc::new(|session| {
        let none = Arc::new(AtomicU64::new(0));
        session.picture = crate::engine::launch_watch::Picture::fixture_with_frames(none.clone());
        session.produced = none;
        Ok(())
    })
}

/// An engine that streams the first of `graphs` and builds the others in turn.
async fn stream(graphs: Vec<Graph>) -> (Arc<Engine>, Log) {
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    stream_on(engine, Arc::new(AtomicBool::new(true)), graphs).await
}

/// The same over an uplink that the test can take away.
async fn stream_on(
    engine: Engine,
    uplink: Arc<AtomicBool>,
    graphs: Vec<Graph>,
) -> (Arc<Engine>, Log) {
    stream_rejecting(engine, uplink, graphs, -1).await
}

async fn stream_rejecting(
    engine: Engine,
    uplink: Arc<AtomicBool>,
    graphs: Vec<Graph>,
    refusal: i32,
) -> (Arc<Engine>, Log) {
    gst::init().unwrap();
    let engine = Arc::new(engine);
    engine.set_change_deadlines(fast_deadlines());
    let log = Log::default();
    let (seen, built) = (Arc::clone(&log), AtomicUsize::new(0));
    engine.set_test_session_factory(Arc::new(move || {
        let id = built.fetch_add(1, Ordering::SeqCst);
        let wire = Arc::new(Wire {
            refusal,
            id,
            up: AtomicBool::new(false),
            uplink: Arc::clone(&uplink),
            lost: AtomicBool::new(false),
            log: Arc::clone(&seen),
        });
        let produced = Arc::new(AtomicU64::new(GATE_MIN_FRAMES));
        let live = Arc::new(FrameLiveness::new(0, 0));
        (0..GATE_MIN_FRAMES).for_each(|tick| live.record(tick));
        let mut session = Session::fake_with_gate(wire, produced, live);
        graphs[id](&mut session)?;
        Ok(session)
    }));
    engine.start(start_params()).await.unwrap();
    engine.known_good_tick();
    assert_eq!(*log.lock(), ["dial 0"]);
    (engine, log)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resize_wakes_the_retiring_audio_worker_before_joining_it() {
    let (engine, _) = stream(vec![plain(), plain()]).await;
    let (ready, waiting) = std::sync::mpsc::channel();
    {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        assert!(session.audio_thread.is_none());
        let stop = Arc::clone(&session.audio_stop);
        session.audio_thread = Some(std::thread::spawn(move || {
            // Make one idle poll longer than the fixture's teardown budget.
            ready.send(()).unwrap();
            assert!(!crate::engine::audio::audio_poll_due(
                &stop,
                Duration::from_secs(2)
            ));
        }));
    }
    waiting.recv_timeout(Duration::from_secs(2)).unwrap();
    let change = engine.change_config(delta_720p()).await.unwrap();
    assert_eq!(change.phase, ConfigChangePhase::Applied, "{change:?}");
    engine.stop(None).await.unwrap();
}

#[test]
fn audio_poll_ignores_a_wake_without_retirement() {
    let stop = AtomicBool::new(false);
    let interval = Duration::from_millis(20);
    let start = Instant::now();
    std::thread::current().unpark();
    assert!(crate::engine::audio::audio_poll_due(&stop, interval));
    assert!(start.elapsed() >= interval);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_size_change_goes_back_on_the_same_connection() {
    let refused: Graph = Arc::new(|_| Err(EngineError::Internal("no such size".into())));
    for refusal in [frozen(), refused] {
        let (engine, log) = stream(vec![plain(), refusal, plain()]).await;
        let change = engine.change_config(delta_720p()).await.unwrap();
        assert_eq!(change.phase, ConfigChangePhase::Reverted, "{change:?}");
        assert_eq!(change.state, StreamState::Streaming);
        assert_eq!(*log.lock(), ["dial 0"]);
        engine.stop(None).await.unwrap();
        assert_eq!(*log.lock(), ["dial 0", "close 0"], "Stop closes it");
    }
}

/// The engine also rebuilds the graph by itself when a camera goes or returns. Here its first
/// try fails, and the black picture goes on with the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn camera_recovery_keeps_the_connection() {
    let refused: Graph = Arc::new(|_| Err(EngineError::Internal("no camera".into())));
    let (engine, log) = stream(vec![plain(), refused, plain()]).await;
    Engine::request_internal_transition(
        &mut engine.inner.lock(),
        TransitionKind::Suspend,
        start_params(),
    );
    assert!(engine.internal_transition_tick(&tokio::runtime::Handle::current()));
    tokio::time::timeout(BOUND, async {
        while engine.lifecycle_jobs.has_work() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the recovery ends");
    assert_eq!(engine.inner.lock().state, StreamState::Streaming);
    assert_eq!(*log.lock(), ["dial 0"]);
    engine.stop(None).await.unwrap();
    assert_eq!(*log.lock(), ["dial 0", "close 0"]);
}

/// The old connection closes first: a receiver may refuse a second one beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_destination_protocol_or_codec_gets_a_connection_of_its_own() {
    let port: Graph = Arc::new(|session| {
        session.transport_cfg.port += 1;
        Ok(())
    });
    let latency: Graph = Arc::new(|session| {
        session.transport_cfg.latency_ms += 1_000;
        Ok(())
    });
    let protocol: Graph = Arc::new(|session| {
        session.relay_protocol = RelayProtocol::Rist;
        Ok(())
    });
    let codec: Graph = Arc::new(|session| {
        session.encode_codec = "h265".into();
        Ok(())
    });
    let network: Graph = Arc::new(|session| {
        session.active_profile = "rtmp_localhost".into();
        Ok(())
    });
    for (what, next) in [
        ("port", port),
        ("latency", latency),
        ("protocol", protocol),
        ("codec", codec),
        ("network source", network),
    ] {
        let (engine, log) = stream(vec![plain(), next]).await;
        let change = engine.change_config(delta_720p()).await.unwrap();
        assert_eq!(change.phase, ConfigChangePhase::Applied, "{what}");
        assert_eq!(*log.lock(), ["dial 0", "close 0", "dial 1"], "{what}");
        engine.stop(None).await.unwrap();
    }
}

/// A codec change is known before the old graph goes, and closes with it as before: closing
/// only when the new graph dials would give the receiver no time to let go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_codec_change_closes_the_connection_before_the_new_graph_is_built() {
    let at_build = Arc::new(Mutex::new(None));
    let log = Arc::new(std::sync::OnceLock::<Log>::new());
    let h265: Graph = Arc::new(|session| {
        session.encode_codec = "h265".into();
        Ok(())
    });
    let h264: Graph = {
        let (at_build, log) = (Arc::clone(&at_build), Arc::clone(&log));
        Arc::new(move |_| {
            *at_build.lock() = Some(log.get().unwrap().lock().clone());
            Ok(())
        })
    };
    let (engine, wires) = stream(vec![h265, h264]).await;
    log.set(wires).unwrap();
    let delta = ChangeConfigParams {
        codec: Some(WireVideoCodec::H264),
        ..Default::default()
    };
    let change = engine.change_config(delta).await.unwrap();
    assert_eq!(change.phase, ConfigChangePhase::Applied, "{change:?}");
    assert_eq!(
        at_build.lock().take().unwrap(),
        ["dial 0", "close 0"],
        "still open while the new graph was built"
    );
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dead_connection_is_replaced() {
    let (engine, log) = stream(vec![plain(), plain()]).await;
    let transport = Arc::clone(&engine.inner.lock().session.as_ref().unwrap().transport);
    transport.stop();
    let change = engine.change_config(delta_720p()).await.unwrap();
    assert_eq!(change.phase, ConfigChangePhase::Applied);
    assert_eq!(*log.lock(), ["dial 0", "close 0", "dial 1"]);
    engine.stop(None).await.unwrap();
}

/// Passthrough paces at what libsrt measures. The old graph's floor would stay in force.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn passthrough_takes_the_connection_without_the_old_pacing() {
    let passthrough: Graph = Arc::new(|session| {
        session.mode = SessionMode::Passthrough;
        session.encoder = None;
        Ok(())
    });
    let (engine, log) = stream(vec![plain(), passthrough]).await;
    let change = engine.change_config(delta_720p()).await.unwrap();
    assert_eq!(change.phase, ConfigChangePhase::Applied, "{change:?}");
    assert_eq!(*log.lock(), ["dial 0", "unpaced 0"]);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_that_ends_the_stream_closes_the_connection() {
    let refused = || -> Graph { Arc::new(|_| Err(EngineError::Internal("refused".into()))) };
    let (engine, log) = stream(vec![plain(), refused(), refused()]).await;
    let change = engine.change_config(delta_720p()).await.unwrap();
    assert_eq!(change.phase, ConfigChangePhase::RollbackFailed);
    assert_eq!(*log.lock(), ["dial 0", "close 0"]);
}

/// Nobody has the connection while the new graph is being built, and Stop answers only once
/// everything is closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_during_the_change_closes_the_connection_before_it_answers() {
    let (building, at_build) = std::sync::mpsc::channel();
    let (resume, held) = std::sync::mpsc::channel::<()>();
    let held = Mutex::new(held);
    let slow: Graph = Arc::new(move |_| {
        building.send(()).unwrap();
        held.lock().recv_timeout(BOUND).unwrap();
        Ok(())
    });
    let (engine, log) = stream(vec![plain(), slow]).await;
    let stream = engine.inner.lock().current_stream().unwrap().0;
    let changing = Arc::clone(&engine);
    let change = tokio::spawn(async move { changing.change_config(delta_720p()).await });
    tokio::task::spawn_blocking(move || at_build.recv_timeout(BOUND).unwrap())
        .await
        .unwrap();

    let (stopping, seen) = (Arc::clone(&engine), Arc::clone(&log));
    let stop = tokio::spawn(async move {
        let params = StopParams {
            attempt_id: Some(stream),
            cause: Some(StopCause::Operator),
            ..StopParams::default()
        };
        stopping.stop(Some(params)).await.unwrap();
        let at_answer = seen.lock().clone();
        at_answer
    });
    let mut tick = tokio::time::interval(Duration::from_millis(2));
    let mut resume = Some(resume);
    let answered = tokio::time::timeout(BOUND, async {
        tokio::pin!(stop);
        loop {
            tokio::select! {
                at_answer = &mut stop => return at_answer.unwrap(),
                _ = tick.tick() => {
                    if resume.is_some() && engine.inner.lock().stop_cuts_in(CutIn::Apply) {
                        resume.take().unwrap().send(()).unwrap();
                    }
                    engine.session_retirement_tick();
                }
            }
        }
    });
    assert_eq!(
        answered.await.expect("Stop answers"),
        ["dial 0", "close 0"],
        "the connection outlived Stop"
    );
    let change = change.await.unwrap().unwrap();
    assert_eq!(change.reason.as_deref(), Some("stopped"));
}
