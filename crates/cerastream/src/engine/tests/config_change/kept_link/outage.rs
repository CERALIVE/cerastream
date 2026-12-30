//! A graph replaced while the uplink is down. Before, every new graph got one dial and a failed
//! dial counted as bad settings, so the change, its undo and then the stream ended. Now the
//! stream goes on with the retries it had.
use super::*;
use crate::engine::{kept_link::is_outage, TS_PACKET_LEN};
use cerastream_transport::reconnect::{
    ReconnectEpisode, ReconnectState, ReconnectStep, RECONNECT_DEFAULT_MAX_ATTEMPTS,
};

/// How far the engine clock is at the start of a test: past any backoff.
const CLOCK: Duration = Duration::from_secs(60);
/// Further than it gets in one, so a retry waiting from here on never comes due by itself.
pub(in crate::engine) const LATER_MS: u64 = 3_600_000;
/// The retry that is waiting when the graph is replaced.
const RETRY: i32 = 5;

fn after_failed_dials(dials: i32) -> ReconnectEpisode {
    let mut episode = ReconnectEpisode::default();
    episode.begin();
    for _ in 0..dials {
        assert_eq!(episode.poll(0), ReconnectStep::Wait);
        let due = episode.next_attempt_at_ms().unwrap();
        assert_eq!(episode.poll(due), ReconnectStep::Attempt);
    }
    episode
}

/// The same outage, with its next retry waiting from `now_ms` on.
pub(in crate::engine) fn waiting(now_ms: u64) -> ReconnectEpisode {
    let mut episode = after_failed_dials(RETRY - 1);
    assert_eq!(episode.poll(now_ms), ReconnectStep::Wait);
    assert_eq!(episode.attempt_count(), RETRY);
    episode
}

/// A graph that has delivered nothing. Only a known outage lets it through the gate.
fn unsent() -> Graph {
    Arc::new(|session| {
        session.liveness = Arc::new(FrameLiveness::new(0, 0));
        Ok(())
    })
}

fn h265() -> Graph {
    Arc::new(|session| {
        session.encode_codec = "h265".into();
        Ok(())
    })
}

/// A size change goes on with an open connection, a codec change never does.
fn changes() -> [(&'static str, Graph, ChangeConfigParams); 2] {
    let codec = ChangeConfigParams {
        codec: Some(WireVideoCodec::H264),
        ..Default::default()
    };
    [("size", plain(), delta_720p()), ("codec", h265(), codec)]
}

pub(in crate::engine) struct Streaming {
    pub(in crate::engine) engine: Arc<Engine>,
    pub(in crate::engine) uplink: Arc<AtomicBool>,
    pub(in crate::engine) log: Log,
}

/// One scripted wire for every graph of an engine that builds real ones.
pub(in crate::engine) fn wire(engine: &mut Engine) -> (Arc<dyn Transport>, (Arc<AtomicBool>, Log)) {
    engine.origin = Instant::now().checked_sub(CLOCK).unwrap();
    let (uplink, log) = (Arc::new(AtomicBool::new(true)), Log::default());
    let wire = Wire {
        refusal: -1,
        id: 0,
        up: AtomicBool::new(false),
        uplink: Arc::clone(&uplink),
        lost: AtomicBool::new(false),
        log: Arc::clone(&log),
    };
    (Arc::new(wire), (uplink, log))
}

impl Streaming {
    async fn over(uplink: Arc<AtomicBool>, graphs: Vec<Graph>) -> Self {
        let mut engine = Engine::new(Config::default(), HardwareKind::Generic);
        engine.origin = Instant::now().checked_sub(CLOCK).unwrap();
        let (engine, log) = stream_on(engine, Arc::clone(&uplink), graphs).await;
        Self {
            engine,
            uplink,
            log,
        }
    }

    async fn cut_off(graphs: Vec<Graph>, episode: ReconnectEpisode) -> Self {
        let own = Self::over(Arc::new(AtomicBool::new(true)), graphs).await;
        own.cut(episode).await;
        own
    }

    /// The uplink goes, and the real egress worker finds out by sending.
    pub(in crate::engine) async fn cut(&self, episode: ReconnectEpisode) {
        self.uplink.store(false, Ordering::SeqCst);
        self.session(|session| session.reconnect = episode);
        self.produce();
        self.until(|session| session.egress.down.load(Ordering::SeqCst))
            .await;
    }

    /// The uplink is back, and the waiting retry comes due.
    pub(in crate::engine) async fn reconnect(&self) {
        self.uplink.store(true, Ordering::SeqCst);
        self.session(|session| session.reconnect = waiting(0));
        self.until(|session| !session.egress.down.load(Ordering::SeqCst))
            .await;
    }

    pub(in crate::engine) fn session<T>(&self, look: impl FnOnce(&mut Session) -> T) -> T {
        look(self.engine.inner.lock().session.as_mut().unwrap())
    }

    fn produce(&self) {
        let now_ms = self.engine.egress_ctx().now_ms();
        self.session(|session| session.egress.ring.push(&[0x47; TS_PACKET_LEN], now_ms));
    }

    async fn until(&self, reached: impl Fn(&Session) -> bool) {
        tokio::time::timeout(BOUND, async {
            while !self.session(|session| reached(session)) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the egress worker gets there");
    }

    /// On air without a connection, with the very retry that was waiting before.
    pub(in crate::engine) fn expect_the_same_retry(&self, what: &str) {
        assert_eq!(self.engine.inner.lock().state, StreamState::Streaming);
        let (down, episode) = self.session(|session| {
            let down = session.egress.down.load(Ordering::SeqCst);
            (down, session.reconnect)
        });
        assert!(down, "{what}");
        assert_eq!(episode.attempt_count(), RETRY, "{what}: a new window");
        let due = waiting(LATER_MS).next_attempt_at_ms();
        assert_eq!(episode.next_attempt_at_ms(), due, "{what}");
        assert_eq!(*self.log.lock(), ["dial 0", "close 0"], "{what}");
    }

    /// The uplink returns and that retry comes due: `wire` connects and carries the program.
    pub(in crate::engine) async fn expect_return_on(&self, wire: usize) {
        self.reconnect().await;
        self.produce();
        self.until(|session| session.liveness.count() > 0).await;
        let dial = format!("dial {wire}");
        assert_eq!(*self.log.lock(), ["dial 0", "close 0", dial.as_str()]);
        self.engine.stop(None).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_permanent_worker_refusal_cannot_restart_on_replacement() {
    let mut engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.origin = Instant::now().checked_sub(CLOCK).unwrap();
    let uplink = Arc::new(AtomicBool::new(true));
    let (engine, log) = stream_rejecting(
        engine,
        uplink.clone(),
        vec![plain(), unsent(), unsent()],
        1401,
    )
    .await;
    let own = Streaming {
        engine,
        uplink,
        log,
    };
    own.uplink.store(false, Ordering::SeqCst);
    own.produce();
    own.until(|s| s.egress.terminal.load(Ordering::Acquire))
        .await;
    assert_eq!(*own.log.lock(), ["dial 0", "close 0", "dial 0"]);
    assert_ne!(own.session(|s| s.reconnect.state()), ReconnectState::Failed);
    // Even a reachable network cannot clear an authorization refusal.
    own.uplink.store(true, Ordering::SeqCst);
    let result = own.engine.change_config(delta_720p()).await.unwrap();
    assert_eq!(result.state, StreamState::Streaming, "{result:?}");
    let terminal = own.session(|s| s.egress.terminal.load(Ordering::Acquire));
    let dials = own
        .log
        .lock()
        .iter()
        .filter(|e| e.starts_with("dial"))
        .count();
    own.engine.stop(None).await.unwrap();
    assert!(
        terminal,
        "graph replacement cleared permanent refusal: {result:?}"
    );
    assert_eq!(dials, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_during_an_outage_goes_on_with_the_same_retries() {
    for (what, first, delta) in changes() {
        let graphs = vec![first, unsent(), unsent()];
        let own = Streaming::cut_off(graphs, waiting(LATER_MS)).await;
        let change = own.engine.change_config(delta).await.unwrap();
        assert_eq!(
            change.phase,
            ConfigChangePhase::Applied,
            "{what}: {change:?}"
        );
        own.expect_the_same_retry(what);
        own.expect_return_on(1).await;
    }
}

/// The settings are bad here, so the undo runs. It has no connection either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_refused_during_an_outage_is_undone_and_goes_on_with_the_same_retries() {
    let graphs = vec![plain(), frozen(), unsent()];
    let own = Streaming::cut_off(graphs, waiting(LATER_MS)).await;
    let change = own.engine.change_config(delta_720p()).await.unwrap();
    assert_eq!(change.phase, ConfigChangePhase::Reverted, "{change:?}");
    own.expect_the_same_retry("undo");
    own.expect_return_on(2).await;
}

/// The engine rebuilds by itself when a camera goes or returns. The first graph it tries must
/// do, not the black one after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn camera_recovery_during_an_outage_goes_on_with_the_same_retries() {
    let graphs = vec![plain(), unsent(), unsent()];
    let own = Streaming::cut_off(graphs, waiting(LATER_MS)).await;
    Engine::request_internal_transition(
        &mut own.engine.inner.lock(),
        TransitionKind::Suspend,
        start_params(),
    );
    assert!(own
        .engine
        .internal_transition_tick(&tokio::runtime::Handle::current()));
    crate::engine::internal_transition_tests::wait_for_recovery_job(&own.engine).await;
    own.expect_the_same_retry("camera");
    own.expect_return_on(1).await;
}

/// The uplink can also go between two graphs, where no egress worker sees it: after the change
/// closed the connection, or while the connection waits for the next graph.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_uplink_lost_between_two_graphs_does_not_end_the_stream() {
    for (what, first, delta) in changes() {
        let uplink = Arc::new(AtomicBool::new(true));
        let network = Arc::clone(&uplink);
        let lost: Graph = Arc::new(move |session| {
            network.store(false, Ordering::SeqCst);
            unsent()(session)
        });
        let own = Streaming::over(uplink, vec![first, lost, unsent()]).await;
        let change = own.engine.change_config(delta).await.unwrap();
        assert_eq!(
            change.phase,
            ConfigChangePhase::Applied,
            "{what}: {change:?}"
        );
        assert_eq!(change.state, StreamState::Streaming, "{what}");
        // A first retry may already follow.
        assert_eq!(
            own.log.lock()[..3],
            ["dial 0", "close 0", "dial 1"],
            "{what}"
        );
        assert!(
            own.session(|session| session.egress.down.load(Ordering::SeqCst)),
            "{what}"
        );
        own.engine.stop(None).await.unwrap();
    }
}

/// No retry is left, so nothing but the change would dial again. If that fails too, the
/// watchdog restarts the engine, as it would have without the change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_after_the_last_retry_dials_once() {
    for (back, next) in [(false, unsent()), (true, plain())] {
        let graphs = vec![plain(), next, unsent()];
        let spent = after_failed_dials(RECONNECT_DEFAULT_MAX_ATTEMPTS);
        let own = Streaming::cut_off(graphs, spent).await;
        own.until(|session| session.egress.terminal.load(Ordering::SeqCst))
            .await;
        own.uplink.store(back, Ordering::SeqCst);
        let change = own.engine.change_config(delta_720p()).await.unwrap();
        assert_eq!(change.phase, ConfigChangePhase::Applied, "{change:?}");
        assert_eq!(change.state, StreamState::Streaming);
        if back {
            assert!(own.session(|session| !session.egress.down.load(Ordering::SeqCst)));
        } else {
            own.until(|session| session.egress.terminal.load(Ordering::SeqCst))
                .await;
            let state = own.session(|session| session.reconnect.state());
            assert_eq!(state, ReconnectState::Failed);
        }
        assert_eq!(*own.log.lock(), ["dial 0", "close 0", "dial 1"], "{back}");
        own.engine.stop(None).await.unwrap();
    }
}

/// The worker takes the request within 20 ms, but the outage lasts.
#[test]
fn the_gate_waives_sending_for_the_whole_outage() {
    gst::init().unwrap();
    let session = Session::fake(Arc::new(Wire {
        refusal: -1,
        id: 0,
        up: AtomicBool::new(false),
        uplink: Arc::default(),
        lost: AtomicBool::new(false),
        log: Log::default(),
    }));
    assert!(!session.gate_sample().egress_leg());
    session.egress.down.store(true, Ordering::SeqCst);
    assert!(!session.reconnect_request.load(Ordering::SeqCst));
    assert!(session.gate_sample().egress_leg());
}

/// A receiver that says no, and a dial that the engine called off, are not the uplink.
#[test]
fn only_a_dial_that_the_worker_would_repeat_is_an_outage() {
    const TIMEOUT: i32 = 16;
    const UNAUTHORIZED: i32 = 1401;
    for (error, outage) in [
        (TransportError::Connect(-1), true),
        (TransportError::Connect(TIMEOUT), true),
        (TransportError::Connect(UNAUTHORIZED), false),
        (TransportError::ReconnectCancelled, false),
    ] {
        assert_eq!(is_outage(&error), outage, "{error:?}");
    }
}
