//! The RTMP reader against a gateway that answers like the one on the device: over a
//! real socket, and closing a reader that comes before there is anything to serve.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cerastream_core::config::{AudioBackend, Config};
use cerastream_core::sources::InputKind;
use cerastream_hal::HardwareKind;
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::{Event, EventEnvelope, StopCause};
use cerastream_ipc::messages::{
    ChangeConfigParams, ChangeConfigResult, StartParams, TargetedStopOutcome,
};
use gstreamer::{self as gst, prelude::*};

use super::reader_head;
use crate::engine::srt_ingest_standby_tests::{params, NullTransport};
use crate::engine::{Engine, LEG_B, STANDBY_LEG_ID};
use serde_json::json;

#[path = "rtmp_h265.rs"]
pub(in crate::engine) mod h265;

/// Upper bound for an event that must happen; never a delay.
const BOUND: Duration = Duration::from_secs(30);
const VIDEO: u8 = 9;

fn text(value: &str) -> Vec<u8> {
    let length = u16::try_from(value.len()).unwrap().to_be_bytes();
    [&[2][..], &length, value.as_bytes()].concat()
}

fn number(value: f64) -> Vec<u8> {
    [&[0][..], &value.to_be_bytes()].concat()
}

fn status(code: &str) -> Vec<u8> {
    [&[3, 0, 4][..], b"code", &text(code), &[0, 0, 9]].concat()
}

struct Reader(TcpStream);

impl Reader {
    fn accept(listener: &TcpListener) -> std::io::Result<Self> {
        Self::accept_until(listener, "play")
    }

    /// Answers everything before `last`, but not `last` itself.
    fn accept_until(listener: &TcpListener, last: &str) -> std::io::Result<Self> {
        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(BOUND))?;
        stream.set_nodelay(true)?;
        let mut hello = [0; 1 + 1536];
        stream.read_exact(&mut hello)?;
        if last == "hello" {
            return Ok(Self(stream));
        }
        stream.write_all(&[&[3][..], &[0; 1536], &hello[1..]].concat())?;
        stream.read_exact(&mut hello[1..])?;

        let mut reader = Self(stream);
        reader.wait_for("connect")?;
        if last == "connect" {
            return Ok(reader);
        }
        // One chunk per message from here on.
        reader.send(1, 0, &0x00ff_ffff_u32.to_be_bytes())?;
        let ok = status("NetConnection.Connect.Success");
        reader.send(20, 0, &[text("_result"), number(1.0), vec![5], ok].concat())?;
        reader.wait_for("createStream")?;
        if last == "createStream" {
            return Ok(reader);
        }
        let stream = [text("_result"), number(2.0), vec![5], number(1.0)];
        reader.send(20, 0, &stream.concat())?;
        reader.wait_for("play")?;
        Ok(reader)
    }

    fn wait_for(&mut self, command: &str) -> std::io::Result<()> {
        let (mut seen, mut byte) = (Vec::new(), [0]);
        while !seen.ends_with(command.as_bytes()) {
            self.0.read_exact(&mut byte)?;
            seen.push(byte[0]);
        }
        Ok(())
    }

    fn send(&mut self, kind: u8, ms: u32, body: &[u8]) -> std::io::Result<()> {
        self.send_part(kind, ms, body, body.len())
    }

    /// Announces all of `body` and sends its first `sent` bytes.
    fn send_part(&mut self, kind: u8, ms: u32, body: &[u8], sent: usize) -> std::io::Result<()> {
        let length = u32::try_from(body.len()).unwrap().to_be_bytes();
        let head = [
            &[4],
            &ms.to_be_bytes()[1..],
            &length[1..],
            &[kind, 1, 0, 0, 0],
        ]
        .concat();
        self.0.write_all(&[&head, &body[..sent]].concat())
    }

    fn serve(&mut self, pictures: &[Vec<u8>]) {
        let ok = status("NetStream.Play.Start");
        let playing = [text("onStatus"), number(0.0), vec![5], ok].concat();
        self.send(20, 0, &playing).unwrap();
        for (number, picture) in (0..).zip(pictures) {
            self.send(VIDEO, number * 33, picture).unwrap();
        }
    }

    /// Goes on like a camera, at 30 pictures a second until Stop.
    fn serve_until(&mut self, stop: &mpsc::Receiver<()>, pictures: &[Vec<u8>]) {
        self.serve(pictures);
        let first = u32::try_from(pictures.len()).unwrap();
        for (number, picture) in (first..).zip(pictures[1..].iter().cycle()) {
            let stopped = stop.recv_timeout(Duration::from_millis(33));
            if stopped != Err(mpsc::RecvTimeoutError::Timeout)
                || self.send(VIDEO, number * 33, picture).is_err()
            {
                return;
            }
        }
    }
}

/// The FLV video messages of a real H.264 stream, one per picture at 30 a second.
fn pictures(count: usize) -> Vec<Vec<u8>> {
    gst::init().unwrap();
    let encoder = gst::parse::launch(&format!(
        "videotestsrc pattern=white num-buffers={count} \
           ! video/x-raw,format=I420,width=320,height=180,framerate=30/1 \
           ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=30 \
           ! video/x-h264,stream-format=avc,alignment=au ! appsink name=sink sync=false"
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = encoder.by_name("sink").unwrap();
    let sink = sink.downcast::<gstreamer_app::AppSink>().unwrap();
    encoder.set_state(gst::State::Playing).unwrap();
    let mut messages = Vec::new();
    while let Ok(sample) = sink.pull_sample() {
        if messages.is_empty() {
            let caps = sample.caps().unwrap().structure(0).unwrap();
            let config = caps.get::<gst::Buffer>("codec_data").unwrap();
            let config = config.map_readable().unwrap();
            messages.push([&[0x17, 0, 0, 0, 0][..], &config].concat());
        }
        let buffer = sample.buffer().unwrap();
        let delta = buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
        let kind = if delta { 0x27 } else { 0x17 };
        let picture = buffer.map_readable().unwrap();
        messages.push([&[kind, 1, 0, 0, 0][..], &picture].concat());
    }
    encoder.set_state(gst::State::Null).unwrap();
    assert_eq!(messages.len(), count + 1);
    messages
}

fn source(root: &gst::Bin) -> gst::Element {
    root.iterate_recurse()
        .into_iter()
        .map(Result::unwrap)
        .find(|element| element.factory().is_some_and(|f| f.name() == "rtmp2src"))
        .unwrap()
}

fn dial(root: &gst::Bin, port: u16) {
    source(root).set_property("port", i32::from(port));
}

/// The sockets of this process that still lead to the gateway.
fn open_sockets(port: u16) -> usize {
    let held: Vec<_> = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|fd| std::fs::read_link(fd.unwrap().path()).ok())
        .collect();
    let peer = format!(":{port:04X}");
    ["/proc/self/net/tcp", "/proc/self/net/tcp6"]
        .iter()
        .flat_map(|table| {
            let table = std::fs::read_to_string(table).unwrap();
            table.lines().map(String::from).collect::<Vec<_>>()
        })
        .filter(|row| {
            let columns: Vec<_> = row.split_whitespace().collect();
            let socket = format!("socket:[{}]", columns[9]);
            columns[2].ends_with(&peer) && held.iter().any(|fd| fd.as_os_str() == &socket[..])
        })
        .count()
}

struct Playing(gst::Pipeline);

impl Drop for Playing {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

fn play(port: u16) -> (Playing, mpsc::Receiver<usize>) {
    gst::init().unwrap();
    let (source, demux) = reader_head(&InputKind::RtmpLocalhost).unwrap();
    let pipeline = gst::Pipeline::new();
    pipeline.add_many([&source, &demux]).unwrap();
    source.link(&demux).unwrap();
    let (picture, pictures) = mpsc::channel();
    let graph = pipeline.downgrade();
    demux.connect_pad_added(move |_, pad| {
        let sink = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .property("sync", false)
            .build()
            .unwrap();
        graph.upgrade().unwrap().add(&sink).unwrap();
        sink.sync_state_with_parent().unwrap();
        let picture = picture.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let _ = picture.send(info.buffer().unwrap().size());
            gst::PadProbeReturn::Ok
        })
        .unwrap();
        pad.link(&sink.static_pad("sink").unwrap()).unwrap();
    });
    dial(pipeline.upcast_ref(), port);
    let playing = Playing(pipeline);
    playing.0.set_state(gst::State::Playing).unwrap();
    (playing, pictures)
}

/// Ends a gateway that answers every reader: one that only connects is its last.
fn retire_gateway<T>(port: u16, gateway: std::thread::JoinHandle<T>) -> T {
    drop(TcpStream::connect(("127.0.0.1", port)));
    gateway.join().unwrap()
}

fn gateway() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

/// A still picture leaves the encoder in a few hundred bytes. Its reader has to hand it
/// over before the pictures of the next tenth of a second fill up the same read.
#[test]
fn a_small_picture_is_not_held_for_later_ones() {
    const PICTURE: usize = 400;
    const BEHIND: usize = 2;
    let (listener, port) = gateway();
    let config = pictures(1).swap_remove(0);
    let served = std::thread::spawn(move || {
        let mut reader = Reader::accept(&listener).unwrap();
        reader.serve(&[config]);
        reader
    });
    let (_playing, out) = play(port);
    let mut reader = served.join().unwrap();
    for number in 0..60 {
        let kind = if number == 0 { 0x17 } else { 0x27 };
        let picture = [&[kind, 1, 0, 0, 0][..], &[7; PICTURE]].concat();
        reader.send(VIDEO, number * 33 + 1, &picture).unwrap();
        if number as usize >= BEHIND {
            let size = out
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("picture {} is held back", number as usize - BEHIND));
            assert_eq!(size, PICTURE);
        }
    }
}

#[test]
fn a_reader_that_comes_too_early_dials_again() {
    let (listener, port) = gateway();
    let served = std::thread::spawn(move || {
        let stream = pictures(30);
        for _ in 0..2 {
            Reader::accept(&listener).unwrap();
        }
        let mut reader = Reader::accept(&listener).unwrap();
        reader.serve(&stream);
        reader
    });
    let (playing, out) = play(port);
    let first = out.recv_timeout(BOUND);
    let bus = playing.0.bus().unwrap();
    let error = bus.pop_filtered(&[gst::MessageType::Error]);
    assert!(error.is_none(), "{error:?}");
    first.expect("the third dial is served");
    served.join().unwrap();
}

#[test]
fn a_gateway_that_goes_away_is_reported() {
    let (listener, port) = gateway();
    let gone = std::thread::spawn(move || {
        let reader = Reader::accept(&listener).unwrap();
        drop(listener);
        drop(reader);
    });
    let (playing, _out) = play(port);
    gone.join().unwrap();
    let bus = playing.0.bus().unwrap();
    let bound = gst::ClockTime::try_from(BOUND).unwrap();
    let message = bus
        .timed_pop_filtered(bound, &[gst::MessageType::Error])
        .expect("nobody listens any more");
    let gst::MessageView::Error(error) = message.view() else {
        unreachable!()
    };
    assert!(error.error().matches(gst::ResourceError::OpenRead));
}

#[test]
fn a_reader_closed_while_it_waits_stays_closed() {
    let (listener, port) = gateway();
    let refused = std::thread::spawn(move || {
        Reader::accept(&listener).unwrap();
        listener
    });
    let (playing, _out) = play(port);
    let listener = refused.join().unwrap();
    let (gone, closed) = mpsc::channel();
    source(playing.0.upcast_ref()).add_weak_ref_notify(move || {
        let _ = gone.send(());
    });
    drop(playing);
    // A redial on its way keeps its source until it is done.
    closed.recv_timeout(BOUND).expect("the source is let go of");
    listener.set_nonblocking(true).unwrap();
    let dialed = listener.accept().unwrap_err();
    assert_eq!(dialed.kind(), std::io::ErrorKind::WouldBlock);
}

/// The gateway stops answering, wherever it was, and keeps its side open. Nobody else can
/// end these connections.
#[test]
fn a_reader_given_up_while_the_gateway_stalls_leaves_nothing_open() {
    let (listener, port) = gateway();
    let (gone, released) = mpsc::channel();
    let mut stalled = Vec::new();
    for last in ["hello", "connect", "createStream", "play"].repeat(3) {
        let (playing, _out) = play(port);
        stalled.push(Reader::accept_until(&listener, last).unwrap());
        let gone = gone.clone();
        source(playing.0.upcast_ref()).add_weak_ref_notify(move || {
            let _ = gone.send(());
        });
        playing.0.send_event(gst::event::Eos::new());
    }
    assert_eq!(open_sockets(port), 0, "of {} readers", stalled.len());
    for _ in &stalled {
        released.recv_timeout(BOUND).expect("a source is let go of");
    }
}

/// A Stop can come while the source is still connecting, and whoever stopped it need not wait
/// for that connection.
#[test]
fn a_connection_made_after_the_hang_up_ends_at_once() {
    gst::init().unwrap();
    let (listener, port) = gateway();
    let source = gst::ElementFactory::make("rtmp2src")
        .property("port", i32::from(port))
        // Its own timeout would end the connection too, but only while the source runs.
        .property("timeout", 0u32)
        .build()
        .unwrap();
    super::rtmp_line::Line::of(&source).hang_up();
    source.set_state(gst::State::Paused).unwrap();
    let (mut made, _) = listener.accept().unwrap();
    made.set_read_timeout(Some(BOUND)).unwrap();
    std::io::copy(&mut made, &mut std::io::sink()).expect("the connection ends");
    source.set_state(gst::State::Null).unwrap();
    assert_eq!(open_sockets(port), 0);
}

/// The gateway stops in the middle of a picture. Whoever closes the reader, first with an
/// end of stream like a Stop, must not depend on what its own thread is still waiting for.
#[test]
fn a_reader_closes_in_the_middle_of_a_picture() {
    let (listener, port) = gateway();
    let config = pictures(1).swap_remove(0);
    let served = std::thread::spawn(move || {
        let picture = [&[0x17, 1, 0, 0, 0][..], &[7; 4096]].concat();
        let mut reader = Reader::accept(&listener).unwrap();
        reader.serve(&[config, picture.clone(), picture.clone()]);
        let half = picture.len() / 2;
        reader.send_part(VIDEO, 99, &picture, half).unwrap();
        reader
    });
    let (playing, out) = play(port);
    out.recv_timeout(BOUND).expect("the reader is served");
    let _silent = served.join().unwrap();
    // A graph that is quarantined is closed, but not freed.
    let _held = playing.0.clone();
    let (closed, close) = mpsc::channel();
    std::thread::spawn(move || {
        playing.0.send_event(gst::event::Eos::new());
        drop(playing);
        let _ = closed.send(());
    });
    close.recv_timeout(BOUND).expect("the reader closes");
    assert_eq!(open_sockets(port), 0);
}

/// Only the next Start brings back a publisher that left.
#[test]
fn the_end_of_a_served_stream_is_not_held_back() {
    let (listener, port) = gateway();
    let served = std::thread::spawn(move || {
        Reader::accept(&listener).unwrap().serve(&pictures(30));
        listener
    });
    let (playing, out) = play(port);
    out.recv_timeout(BOUND).expect("the reader is served");
    let ended = playing.0.bus().unwrap().timed_pop_filtered(
        gst::ClockTime::try_from(BOUND).unwrap(),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    ended.expect("the end reaches the program");
    drop(playing);
    let listener = served.join().unwrap();
    listener.set_nonblocking(true).unwrap();
    let dialed = listener.accept().unwrap_err();
    assert_eq!(dialed.kind(), std::io::ErrorKind::WouldBlock);
}

#[test]
fn the_reader_passes_the_rk3588_audit() {
    gst::init().unwrap();
    let pipeline = gst::Pipeline::new();
    let audit = cerastream_core::graph::Rk3588PipelineAudit::install(&pipeline);
    let (source, demux) = reader_head(&InputKind::RtmpLocalhost).unwrap();
    pipeline.add_many([&source, &demux]).unwrap();
    audit.violation().unwrap();
}

fn rtmp_engine(port: u16) -> (Arc<Engine>, StartParams) {
    gst::init().unwrap();
    let mut request = params("rtmp");
    request.resolution = Some("852x480".into());
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let (owner, build) = (Arc::downgrade(&engine), request.clone());
    engine.set_test_session_factory(Arc::new(move || {
        let engine = owner.upgrade().expect("engine owns its factory");
        let mut session = engine.build_session_with_audio_backend(&build, AudioBackend::Alsa)?;
        session.transport = Arc::new(NullTransport);
        dial(session.pipeline.upcast_ref(), port);
        Ok(session)
    }));
    (engine, request)
}

async fn start(port: u16) -> (Arc<Engine>, Result<(), EngineError>) {
    let (engine, request) = rtmp_engine(port);
    let started = engine.start(request).await.map(|_| ());
    (engine, started)
}

/// An operator's Stop of whatever the engine is doing.
async fn stop_now(engine: &Engine) {
    let stream = engine
        .inner
        .lock()
        .legacy_stream
        .as_ref()
        .unwrap()
        .id
        .clone();
    let stopped = engine
        .stop_targeted(stream, StopCause::Operator, None)
        .await;
    assert_eq!(
        stopped.unwrap().outcome,
        Some(TargetedStopOutcome::Released)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_just_before_the_first_picture_succeeds() {
    let (listener, port) = gateway();
    let (stop, stopped) = mpsc::channel::<()>();
    let served = std::thread::spawn(move || {
        let stream = pictures(30);
        Reader::accept(&listener).unwrap();
        let mut reader = Reader::accept(&listener).unwrap();
        reader.serve_until(&stopped, &stream);
    });
    let (engine, started) = start(port).await;
    started.expect("the second dial is served");
    engine.stop(None).await.unwrap();
    drop(stop);
    served.join().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_does_not_wait_for_a_publisher_that_froze() {
    let (listener, port) = gateway();
    let served = std::thread::spawn(move || {
        let stream = pictures(30);
        let mut reader = Reader::accept(&listener).unwrap();
        reader.serve(&stream);
        reader
    });
    let (engine, started) = start(port).await;
    started.expect("the reader is served");
    let _frozen = served.join().unwrap();
    engine.stop(None).await.unwrap();
}

/// Plays to one reader, freezes on `false`, goes on with `true`, and leaves once nobody can
/// tell it anything any more.
fn serve_in_turns(listener: &TcpListener, turns: &mpsc::Receiver<bool>) {
    let stream = pictures(30);
    let mut reader = Reader::accept(listener).unwrap();
    reader.serve(&stream);
    let served = Instant::now();
    for picture in stream[1..].iter().cycle() {
        let mut turn = turns.recv_timeout(Duration::from_millis(33));
        if turn == Ok(false) {
            turn = turns
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected);
        }
        let ms = 1000 + u32::try_from(served.elapsed().as_millis()).unwrap();
        if turn == Err(mpsc::RecvTimeoutError::Disconnected)
            || reader.send(VIDEO, ms, picture).is_err()
        {
            return;
        }
    }
}

/// A stream whose publisher froze while a test picture was awaited, so black covers it.
struct Frozen {
    engine: Arc<Engine>,
    input: String,
    events: tokio::sync::broadcast::Receiver<Arc<EventEnvelope>>,
    publisher: mpsc::Sender<bool>,
    served: std::thread::JoinHandle<()>,
}

impl Frozen {
    async fn behind_black() -> Self {
        let (listener, port) = gateway();
        let (publisher, turns) = mpsc::channel();
        let served = std::thread::spawn(move || serve_in_turns(&listener, &turns));
        let (engine, request) = rtmp_engine(port);
        let bus = cerastream_ipc::EventBus::new();
        engine.set_bus(bus.clone());
        engine.start(request).await.expect("the reader is served");
        let (input, picture) = {
            let inner = engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            let picture = session.leg_pad(LEG_B.0).unwrap().clone();
            (session.active.clone(), picture)
        };
        picture.add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop);
        let mut stream = Self {
            engine,
            input,
            events: bus.subscribe(),
            publisher,
            served,
        };

        stream.publisher.send(false).unwrap();
        let owner = stream.engine.clone();
        let request = json!({"input_id": LEG_B.0, "mode": "manual"});
        let params = serde_json::from_value(request).unwrap();
        let picked = tokio::spawn(async move { owner.switch_input(params).await });
        stream.until_shown(STANDBY_LEG_ID).await;
        stream.until_told("has no video; streaming standby").await;
        assert!(picked.await.unwrap().is_err());
        assert!(stream.shows(STANDBY_LEG_ID));
        stream
    }

    fn shows(&self, input: &str) -> bool {
        self.engine.capture_rebind_tick();
        self.engine.inner.lock().session.as_ref().unwrap().active == input
    }

    async fn until_shown(&self, input: &str) {
        let shown = async {
            while !self.shows(input) {
                tokio::task::yield_now().await;
            }
        };
        let shown = tokio::time::timeout(BOUND, shown).await;
        shown.unwrap_or_else(|_| panic!("never shown: {input}"));
    }

    async fn until_told(&mut self, part: &str) {
        let told = async {
            loop {
                let event = self.events.recv().await.expect("no event is missed");
                if matches!(&event.params, Event::Error { reason: Some(reason), .. } if reason.contains(part))
                {
                    return;
                }
            }
        };
        let told = tokio::time::timeout(BOUND, told).await;
        told.unwrap_or_else(|_| panic!("never told: {part}"));
    }

    fn auto_resume(&self) -> Option<bool> {
        let inner = self.engine.inner.lock();
        let capture = inner.session.as_ref().unwrap().capture_status();
        capture.and_then(|capture| capture.network_auto_resume)
    }

    async fn stop(self) {
        self.engine.stop(None).await.unwrap();
        drop(self.publisher);
        self.served.join().unwrap();
    }
}

/// No camera rule covers a network input. Black does while a test picture is awaited, and
/// the input returns once its publisher plays again. The operator is told so.
#[tokio::test(flavor = "multi_thread")]
async fn a_publisher_that_froze_gives_way_to_black_and_returns() {
    let mut stream = Frozen::behind_black().await;
    assert_eq!(stream.auto_resume(), Some(true));

    stream.publisher.send(true).unwrap();
    stream.until_shown(&stream.input).await;
    stream.until_told("restored as the active source").await;
    assert_eq!(stream.auto_resume(), None);
    stream.stop().await;
}

/// Only the next Start brings that one back, and the first status after its end says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_publisher_that_leaves_behind_black_is_not_said_to_return() {
    let mut stream = Frozen::behind_black().await;
    assert_eq!(stream.auto_resume(), Some(true));

    // Its publisher leaves.
    stream.publisher = mpsc::channel().0;
    stream.until_told("network ingest ended").await;
    assert_eq!(stream.auto_resume(), Some(false), "before the next tick");
    assert!(stream.shows(STANDBY_LEG_ID));
    assert_eq!(stream.auto_resume(), Some(false));
    stream.stop().await;
}

fn refuse_every_reader(
    listener: TcpListener,
    closing: mpsc::Sender<Instant>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while let Ok(reader) = Reader::accept(&listener) {
            let _ = closing.send(Instant::now());
            drop(reader);
        }
    })
}

type Change = tokio::task::JoinHandle<Result<ChangeConfigResult, EngineError>>;

/// A running stream changes to RTMP. Unlike the graph of a first Start, one that fails here
/// is told to end and gets time for it before it closes.
async fn change(port: u16) -> (Arc<Engine>, Change) {
    gst::init().unwrap();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let left = parking_lot::Mutex::new(vec!["test", "rtmp", "test"]);
    let owner = Arc::downgrade(&engine);
    engine.set_test_session_factory(Arc::new(move || {
        let engine = owner.upgrade().expect("engine owns its factory");
        let pipeline = left.lock().pop().expect("one change and one way back");
        let mut session =
            engine.build_session_with_audio_backend(&params(pipeline), AudioBackend::Alsa)?;
        session.transport = Arc::new(NullTransport);
        if pipeline == "rtmp" {
            dial(session.pipeline.upcast_ref(), port);
        }
        Ok(session)
    }));
    engine.start(params("test")).await.unwrap();
    engine.known_good.lock().confirm_candidate();
    let change = tokio::spawn({
        let engine = Arc::clone(&engine);
        let change = ChangeConfigParams {
            pipeline: Some("rtmp".into()),
            ..Default::default()
        };
        async move { engine.change_config(change).await }
    });
    (engine, change)
}

/// Nothing comes until the change runs out of time and lets go of this reader.
async fn a_change_that_fails_dials_once(answered: bool) {
    let (listener, port) = gateway();
    let gateway = std::thread::spawn(move || {
        let mut reader = Reader::accept(&listener).unwrap();
        if answered {
            reader.serve(&[]);
        }
        std::io::copy(&mut reader.0, &mut std::io::sink()).expect("the reader lets go");
        drop(reader);
        std::iter::from_fn(|| Reader::accept(&listener).ok()).count()
    });
    let (engine, change) = change(port).await;
    let _refused = change.await.unwrap();
    let again = retire_gateway(port, gateway);
    assert_eq!(again, 0, "dialed again after the change had failed");
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_told_to_end_does_not_dial_again() {
    a_change_that_fails_dials_once(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_told_to_end_before_a_picture_does_not_dial_again() {
    a_change_that_fails_dials_once(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelled_starts_leave_no_socket_open() {
    let (listener, port) = gateway();
    let listener = Arc::new(listener);
    let (engine, request) = rtmp_engine(port);
    // This direct caller needs the same Stop publication runner as IpcServer.
    Arc::clone(&engine).serving();
    let mut stalled = Vec::new();
    for _ in 0..5 {
        let starting = tokio::spawn({
            let (engine, request) = (Arc::clone(&engine), request.clone());
            async move { engine.start(request).await.map(|_| ()) }
        });
        let gateway = Arc::clone(&listener);
        let reader = tokio::task::spawn_blocking(move || Reader::accept(&gateway));
        stalled.push(reader.await.unwrap().unwrap());
        stop_now(&engine).await;
        starting.await.unwrap().expect_err("the Start is cancelled");
    }
    assert_eq!(open_sockets(port), 0, "of {} Starts", stalled.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_calls_off_the_next_dial() {
    let (listener, port) = gateway();
    let (closing, closed) = mpsc::channel();
    let gateway = refuse_every_reader(listener, closing);
    let (engine, change) = change(port).await;
    // This direct caller needs the same Stop publication runner as IpcServer.
    Arc::clone(&engine).serving();
    closed.recv_timeout(BOUND).expect("the first dial");
    let stopping = Instant::now();
    stop_now(&engine).await;
    let _cancelled = change.await.unwrap();
    engine.stop(None).await.unwrap();
    retire_gateway(port, gateway);
    // Closer than the wait before a dial, so this can only be one already on its way.
    let on_its_way = super::rtmp_reader::REDIAL_WAIT / 2;
    let late: Vec<_> = closed
        .try_iter()
        .map(|dialed| dialed.saturating_duration_since(stopping))
        .filter(|after| *after > on_its_way)
        .collect();
    assert!(late.is_empty(), "dialed again after Stop: {late:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_with_nobody_publishing_fails_at_its_limit() {
    let (listener, port) = gateway();
    let (closing, closed) = mpsc::channel();
    let gateway = refuse_every_reader(listener, closing);
    let started = Instant::now();
    let (_engine, refused) = start(port).await;
    let took = started.elapsed();
    let refused = refused.expect_err("nobody publishes").to_string();
    assert!(
        refused.contains("did not reach PLAYING within"),
        "{refused}"
    );
    assert!(took < Duration::from_secs(15), "{took:?}");
    retire_gateway(port, gateway);
    let dials: Vec<_> = closed.try_iter().collect();
    assert!(dials.len() > 2, "it dials until then: {dials:?}");
    let span = dials[dials.len() - 1] - dials[0];
    assert!(span < Duration::from_secs(6), "and no longer: {span:?}");
    let paced = |pair: &[Instant]| pair[1] - pair[0] >= super::rtmp_reader::REDIAL_WAIT;
    assert!(dials.windows(2).all(paced), "and waits in between");
}
