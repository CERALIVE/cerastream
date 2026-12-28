//! The SRT ingest reader must wait between redials (CERALIVE/CeraUI#812).
//!
//! The on-device gateway refuses a reader at once while nobody publishes. The
//! listener here refuses the same way, over a real SRT handshake.

use std::io::Write;
use std::net::UdpSocket;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use cerastream_core::graph::SourceKind;
use cerastream_core::sources::InputKind;
use cerastream_hal::HardwareKind;
use gstreamer::{self as gst, glib, prelude::*};
use parking_lot::Mutex;

use super::network::{paced_reader::PacedReader, splice_network_leg, srt_source};
use super::platform_plan::PlatformPlan;
use super::teardown::{drain_pipeline_eos, DrainOutcome};

const WAIT: Duration = Duration::from_secs(1);
/// Upper bound for an event that must happen; never a delay.
const BOUND: Duration = Duration::from_secs(30);
/// Outlasts `BOUND`, so only a release can end it inside a test.
const HELD: Duration = Duration::from_secs(120);

// Write through libtest's capture so a native crash cannot erase the last phase.
fn phase(label: &str) {
    if std::env::var_os("CERASTREAM_READER_DIAGNOSTIC").is_some() {
        let _ = writeln!(std::io::stderr().lock(), "reader-phase: {label}");
    }
}

fn element(factory: &str) -> gst::Element {
    gst::ElementFactory::make(factory).build().unwrap()
}

/// Stops the graph, then waits until it is gone. A GStreamer thread can hold the
/// last reference, and libsrt crashes if the process exits while that thread closes it.
struct Stopped {
    graph: gst::Pipeline,
    _gone: Gone,
    role: &'static str,
}

impl Stopped {
    fn new(role: &'static str) -> Self {
        let graph = gst::Pipeline::new();
        let _gone = Gone::watch(&graph);
        Self { graph, _gone, role }
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        phase(self.role);
        let _ = self.graph.set_state(gst::State::Null);
        phase("NULL request returned");
    }
}

/// Dropped after the last reference its owner holds, so only other holders can still delay it.
pub(super) struct Gone(mpsc::Receiver<()>);

impl Gone {
    pub(super) fn watch(graph: &gst::Pipeline) -> Self {
        let (gone, released) = mpsc::channel();
        graph.add_weak_ref_notify(move || {
            let _ = gone.send(());
        });
        Self(released)
    }
}

impl Drop for Gone {
    fn drop(&mut self) {
        let released = self.0.recv_timeout(BOUND);
        if !std::thread::panicking() {
            released.expect("the graph was never released");
            phase("graph released");
        }
    }
}

struct Listener {
    port: u16,
    callers: mpsc::Receiver<u32>,
    admitted: mpsc::Receiver<()>,
    _pipeline: Stopped,
}

impl Listener {
    /// A free port can be taken before the listener binds it, so pick again.
    fn refusing(refuse: usize) -> Self {
        gst::init().unwrap();
        (0..5)
            .find_map(|_| Self::try_refusing(refuse))
            .expect("no UDP port for the listener")
    }

    fn try_refusing(refuse: usize) -> Option<Self> {
        phase("listener setup");
        let port = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let source = element("srtsrc");
        source.set_property("uri", format!("srt://127.0.0.1:{port}?mode=listener"));
        source.set_property("authentication", true);
        let (caller, callers) = mpsc::channel();
        let seen = Mutex::new(Vec::new());
        source.connect("caller-connecting", false, move |args| {
            phase("listener caller-connecting");
            assert_eq!(args[2].get::<&str>().unwrap(), "read:publish/live");
            // SRT can ask twice about one attempt. Each attempt has its own port.
            let port = args[1]
                .get::<glib::Object>()
                .unwrap()
                .property::<u32>("port");
            let mut seen = seen.lock();
            let attempt = seen.iter().position(|known| *known == port);
            let attempt = attempt.unwrap_or_else(|| {
                seen.push(port);
                let _ = caller.send(port);
                seen.len() - 1
            });
            Some((attempt >= refuse).to_value())
        });
        let (admit, admitted) = mpsc::channel();
        source.connect("caller-added", false, move |_| {
            let _ = admit.send(());
            None
        });
        let sink = element("fakesink");
        let pipeline = Stopped::new("listener NULL request");
        pipeline.graph.add_many([&source, &sink]).unwrap();
        source.link(&sink).unwrap();
        // READY to PAUSED binds the port before this returns.
        phase("listener PLAYING request");
        pipeline.graph.set_state(gst::State::Playing).ok()?;
        phase("listener PLAYING request returned");
        Some(Self {
            port,
            callers,
            admitted,
            _pipeline: pipeline,
        })
    }

    fn next_caller(&self) {
        self.callers
            .recv_timeout(BOUND)
            .expect("the reader stopped dialing");
    }
}

fn production_leg(kind: &InputKind) -> Stopped {
    let pipeline = Stopped::new("network leg NULL request");
    let (switch, mux, sink) = (
        element("fallbackswitch"),
        element("mpegtsmux"),
        element("fakesink"),
    );
    sink.set_property("async", false);
    pipeline.graph.add_many([&switch, &mux, &sink]).unwrap();
    switch.link(&sink).unwrap();
    splice_network_leg(
        &pipeline.graph,
        &switch,
        &mux,
        SourceKind::SrtPort4000,
        kind,
        &"video/x-raw,format=I420,width=320,height=180,framerate=30/1"
            .parse()
            .unwrap(),
        0,
        None,
        Arc::new(Mutex::new(0)),
        None,
        PlatformPlan::new(HardwareKind::Generic),
    )
    .unwrap();
    pipeline
}

fn held_reader(listener: &Listener) -> (Stopped, PacedReader, gst::Element) {
    phase("caller setup");
    let source = srt_source(listener.port).unwrap();
    let reader = PacedReader::wrap(&source, HELD).unwrap();
    let sink = element("appsink");
    sink.set_property("async", false);
    let pipeline = Stopped::new("caller NULL request");
    pipeline
        .graph
        .add_many([reader.upcast_ref::<gst::Element>(), &sink])
        .unwrap();
    reader.link(&sink).unwrap();
    phase("caller PLAYING request");
    pipeline.graph.set_state(gst::State::Playing).unwrap();
    phase("caller PLAYING request returned");
    listener.next_caller();
    phase("first dial observed");
    assert!(
        reader.wait_parked(BOUND),
        "the reader never reached its wait"
    );
    phase("caller parked");
    (pipeline, reader, sink)
}

fn within_bound<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || done.send(work()));
    finished
        .recv_timeout(BOUND)
        .expect("held by the reader's wait")
}

fn refuse(source: &gst::Element) {
    gst::element_warning!(source, gst::ResourceError::Read, ("refused"));
}

#[test]
fn refused_reader_waits_before_every_redial() {
    let listener = Listener::refusing(usize::MAX);
    let reader = production_leg(&InputKind::SrtIngest {
        port: listener.port,
    });
    // Taken before the first dial, so a slow host can only make this pass later.
    let started = Instant::now();
    reader.graph.set_state(gst::State::Playing).unwrap();
    for _ in 0..4 {
        listener.next_caller();
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed >= WAIT * 3,
        "four dials need three waits, took {elapsed:?}"
    );
}

#[test]
fn refused_reader_attaches_by_itself_once_admitted() {
    let listener = Listener::refusing(2);
    let reader = production_leg(&InputKind::SrtIngest {
        port: listener.port,
    });
    reader.graph.set_state(gst::State::Playing).unwrap();
    for _ in 0..3 {
        listener.next_caller();
    }
    listener
        .admitted
        .recv_timeout(BOUND)
        .expect("the third caller never attached");
}

#[test]
fn held_reader_does_not_dial_until_released() {
    phase("test entered");
    let listener = Listener::refusing(usize::MAX);
    let (_pipeline, reader, _) = held_reader(&listener);
    assert!(
        listener.callers.try_recv().is_err(),
        "the reader dialed again before its wait"
    );
    phase("release caller");
    reader.release();
    listener.next_caller();
    phase("redial observed");
}

#[test]
fn stop_ends_the_wait() {
    let listener = Listener::refusing(usize::MAX);
    let (pipeline, _reader, _) = held_reader(&listener);
    let graph = pipeline.graph.clone();
    within_bound(move || graph.set_state(gst::State::Null)).unwrap();
    assert_eq!(pipeline.graph.current_state(), gst::State::Null);
}

#[test]
fn stop_drain_completes_through_a_held_reader() {
    let listener = Listener::refusing(usize::MAX);
    let (pipeline, _reader, sink) = held_reader(&listener);
    assert_eq!(
        drain_pipeline_eos(&pipeline.graph, &sink, Instant::now() + BOUND).unwrap(),
        DrainOutcome::Complete
    );
}

#[test]
fn unreleased_wait_lasts_to_its_deadline() {
    gst::init().unwrap();
    let source = element("fakesrc");
    let wait = Duration::from_millis(50);
    let _reader = PacedReader::wrap(&source, wait).unwrap();
    let started = Instant::now();
    refuse(&source);
    assert!(started.elapsed() >= wait);
}

#[test]
fn reader_released_before_its_wait_does_not_wait() {
    gst::init().unwrap();
    let source = element("fakesrc");
    let reader = PacedReader::wrap(&source, HELD).unwrap();
    reader.release();
    within_bound(move || refuse(&source));
}

#[test]
fn only_the_srt_leg_is_held_back() {
    gst::init().unwrap();
    for (kind, held) in [
        (InputKind::SrtIngest { port: 4001 }, true),
        (InputKind::RtmpLocalhost, false),
    ] {
        let leg = production_leg(&kind);
        let found = leg
            .graph
            .iterate_recurse()
            .into_iter()
            .map(Result::unwrap)
            .any(|element| element.is::<PacedReader>());
        assert_eq!(found, held, "{}", kind.tag());
    }
}
