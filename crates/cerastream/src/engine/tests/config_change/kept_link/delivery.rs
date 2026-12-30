//! Only registered by a single exact child of the recorded-camera fixture.
use super::*;
use std::ops::Range;
#[path = "decode.rs"]
mod playback;
pub(in crate::engine) use playback::{decode, program, verify};

static PORT: AtomicUsize = AtomicUsize::new(0);
type Tap = Arc<Mutex<Vec<u8>>>;
static GRAPHS: Mutex<Vec<Tap>> = Mutex::new(Vec::new());
static ACCEPTED: Mutex<Vec<u8>> = Mutex::new(Vec::new());
struct Mirror(Arc<dyn Transport>);
impl Transport for Mirror {
    fn start(&self, cfg: &TransportConfig) -> Result<(), TransportError> {
        self.0.start(cfg)
    }
    fn start_cancellable(
        &self,
        cfg: &TransportConfig,
        cancel: &cerastream_transport::ReconnectCancel,
    ) -> Result<(), TransportError> {
        self.0.start_cancellable(cfg, cancel)
    }
    fn reconnect(
        &self,
        cfg: &TransportConfig,
        cancel: &cerastream_transport::ReconnectCancel,
    ) -> Result<(), TransportError> {
        self.0.reconnect(cfg, cancel)
    }
    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        let n = self.0.send(payload)?;
        ACCEPTED.lock().extend_from_slice(&payload[..n]);
        Ok(n)
    }
    fn peer_playout_delay(&self) -> Duration {
        self.0.peer_playout_delay()
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        self.0.stats()
    }
    fn set_input_rate_floor(&self, rate: u32) {
        self.0.set_input_rate_floor(rate);
    }
    fn stop(&self) {
        self.0.stop();
    }
}

pub(in crate::engine) fn observe(session: &mut Session) {
    let port = PORT.load(Ordering::Acquire);
    if port == 0 || port != usize::from(session.transport_cfg.port) {
        return;
    }
    let sources: Vec<_> = session
        .pipeline
        .children()
        .into_iter()
        .filter(|e| e.factory().is_some_and(|f| f.name() == "audiotestsrc"))
        .collect();
    assert_eq!(sources.len(), 1);
    sources[0].set_property_from_str("wave", "sine");
    sources[0].set_property("freq", 750.0_f64);
    let mut graphs = GRAPHS.lock();
    if graphs.is_empty() {
        opening::stage(session);
        session.transport = Arc::new(Mirror(session.transport.clone()));
    }
    graphs.push(attach(&session.program_sink, usize::MAX).0);
}

#[path = "opening.rs"]
pub(in crate::engine) mod opening;

impl Receiver {
    // Fence on fresh source data, then count access units actually received.
    pub(in crate::engine) fn phase(&self, engine: &Engine, count: usize) -> Range<usize> {
        self.expect_tracks(engine);
        let start = self.got.0.lock().bytes.len();
        assert!(self.wait(|got| timeline::times(&got.bytes[start..]).video.len() >= count));
        let got = self.got.0.lock();
        assert_eq!(got.callers, ["caller-added"]);
        start..got.bytes.len()
    }
    pub(in crate::engine) fn measured() -> Self {
        Self::listen().measure()
    }
    pub(in crate::engine) fn measure(self) -> Self {
        let receiver = self;
        assert_eq!(PORT.swap(usize::from(receiver.port), Ordering::AcqRel), 0);
        receiver.got.0.lock().arrivals = Some(Vec::new());
        receiver
    }

    pub(in crate::engine) fn begin(&self, sink: &gst::Element) -> MeasuredTap {
        let from = self.got.0.lock().bytes.len();
        let (sent, pad, probe) = attach(sink, 4_000_001);
        MeasuredTap {
            from,
            sent,
            pad,
            probe: Some(probe),
        }
    }

    pub(in crate::engine) fn received(
        &self,
        mut tap: MeasuredTap,
    ) -> (std::ops::Range<usize>, Vec<u8>, Instant) {
        tap.pad.remove_probe(tap.probe.take().unwrap());
        let sent = std::mem::take(&mut *tap.sent.lock());

        assert!(sent.len() <= 4_000_000, "INCONCLUSIVE sender limit");
        assert!(sent.len() >= 1316, "INCONCLUSIVE short mux tap");
        let from = tap.from;
        let head = &sent[..1316];
        assert!(
            self.wait(|got| position(&got.bytes[from..], head).is_some()),
            "fresh tap missing"
        );
        let got = self.got.0.lock();
        let start = from + position(&got.bytes[from..], head).unwrap();
        drop(got);
        let end = start + sent.len();
        assert!(self.wait(|got| got.bytes.len() >= end));
        let got = self.got.0.lock();
        assert_eq!(got.callers, ["caller-added"]);
        assert!(got.bytes[start..end] == sent[..]);
        let arrived = got
            .arrivals
            .as_ref()
            .unwrap()
            .iter()
            .find(|(_, n)| *n >= end)
            .unwrap()
            .0;
        eprintln!("range {from} {start} {end} {:?}", got.callers);
        (start..end, sent, arrived)
    }

    pub(in crate::engine) async fn stop_and_finish(
        self,
        engine: &Engine,
        epoch: Instant,
    ) -> Recording {
        use crate::engine::lifecycle::StopLockWitness;
        use std::future::{poll_fn, Future};
        use std::sync::mpsc;
        let custody = engine.lifecycle.lock().await;
        let before = engine.inner.lock().untargeted_stops;
        let (entering, entered) = mpsc::channel();
        let (found, observed) = mpsc::channel();
        *engine.stop_lock_witness.lock() = Some(StopLockWitness { entering, found });
        assert_eq!(self.got.0.lock().callers, ["caller-added"]);
        let request = Instant::now();
        let mut stop = Box::pin(engine.stop(None));
        poll_fn(|cx| {
            assert!(stop.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        entered.try_recv().unwrap();
        assert!(observed.try_recv().unwrap().1.is_some());
        assert_eq!(engine.inner.lock().untargeted_stops, before + 1);
        let admitted = {
            let got = self.got.0.lock();
            assert_eq!(got.callers, ["caller-added"]);
            Instant::now()
        };
        drop(custody);
        let reply = stop.await.unwrap();
        assert_eq!(reply.state, StreamState::Idle);
        assert!(engine.inner.lock().session.is_none());
        let answered = Instant::now();
        self.expect_closed();
        drop(self._pipeline);
        let mut got = self.got.0.lock();
        assert_eq!(got.callers, ["caller-added", "caller-removed"]);
        let ns = |at: Instant| at.duration_since(epoch).as_nanos();
        let (add, remove) = (got.events[0], got.events[1]);
        eprintln!(
            "stop {} {} {} {} {} {:?} {:?}",
            ns(add),
            ns(request),
            ns(admitted),
            ns(remove),
            ns(answered),
            reply.state,
            got.callers
        );
        assert!(add < request && request <= admitted && admitted < remove);
        let (at, end) = got.arrivals.as_ref().unwrap().last().unwrap();
        assert_eq!(*end, got.bytes.len());
        eprintln!("last arrival {} {end}", ns(*at));
        let bytes = std::mem::take(&mut got.bytes);
        drop(got);
        PORT.store(0, Ordering::Release);
        let graphs = std::mem::take(&mut *GRAPHS.lock());
        let accepted = std::mem::take(&mut *ACCEPTED.lock());
        let mut mux = Vec::new();
        let mut starts = Vec::new();
        for tap in graphs {
            starts.push(mux.len());
            mux.extend_from_slice(&tap.lock());
        }
        let difference = |other: &[u8]| {
            mux.iter()
                .zip(other)
                .position(|(a, b)| a != b)
                .unwrap_or_else(|| mux.len().min(other.len()))
        };
        eprintln!("mux={} accepted={} listener={} graphs={starts:?} matched prefixes: accepted={} listener={}",mux.len(),accepted.len(),bytes.len(),difference(&accepted),difference(&bytes));
        assert!(!mux.is_empty());
        Recording {
            bytes,
            accepted,
            mux,
            starts,
        }
    }
}

pub(in crate::engine) struct MeasuredTap {
    from: usize,
    sent: Arc<Mutex<Vec<u8>>>,
    pad: gst::Pad,
    probe: Option<gst::PadProbeId>,
}

impl MeasuredTap {
    pub(in crate::engine) fn snapshot(&self) -> Vec<u8> {
        let bytes = self.sent.lock();
        bytes.clone()
    }
}

impl Drop for MeasuredTap {
    fn drop(&mut self) {
        if let Some(probe) = self.probe.take() {
            self.pad.remove_probe(probe);
        }
    }
}

pub(in crate::engine) struct Recording {
    bytes: Vec<u8>,
    accepted: Vec<u8>,
    mux: Vec<u8>,
    starts: Vec<usize>,
}
impl std::ops::Deref for Recording {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        &self.bytes
    }
}
impl Recording {
    pub(in crate::engine) fn graphs(&self) -> usize {
        self.starts.len()
    }
    pub(in crate::engine) fn complete(&self) {
        assert!(self.mux == self.accepted, "mux and accepted sends differ");
        assert!(
            self.accepted == self.bytes,
            "accepted sends and listener differ"
        );
    }
}
