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
use gstreamer::{self as gst, prelude::*};

use super::reader_head;
use crate::engine::srt_ingest_standby_tests::{params, NullTransport};
use crate::engine::Engine;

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
        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(BOUND))?;
        stream.set_nodelay(true)?;
        let mut hello = [0; 1 + 1536];
        stream.read_exact(&mut hello)?;
        stream.write_all(&[&[3][..], &[0; 1536], &hello[1..]].concat())?;
        stream.read_exact(&mut hello[1..])?;

        let mut reader = Self(stream);
        reader.wait_for("connect")?;
        // One chunk per message from here on.
        reader.send(1, 0, &0x00ff_ffff_u32.to_be_bytes())?;
        let ok = status("NetConnection.Connect.Success");
        reader.send(20, 0, &[text("_result"), number(1.0), vec![5], ok].concat())?;
        reader.wait_for("createStream")?;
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
        let length = u32::try_from(body.len()).unwrap().to_be_bytes();
        let head = [
            &[4],
            &ms.to_be_bytes()[1..],
            &length[1..],
            &[kind, 1, 0, 0, 0],
        ]
        .concat();
        self.0.write_all(&[&head, body].concat())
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
        .find(|element| element.factory().is_some_and(|f| f.name() == "rtmpsrc"))
        .unwrap()
}

fn dial(root: &gst::Bin, port: u16) {
    let location = format!("rtmp://127.0.0.1:{port}/publish/live");
    source(root).set_property("location", location);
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

/// Only the next Start brings back a publisher that left.
#[test]
fn the_end_of_a_served_stream_is_not_held_back() {
    let (listener, port) = gateway();
    std::thread::spawn(move || {
        Reader::accept(&listener).unwrap().serve(&pictures(30));
        // `rtmpsrc` looks once more by itself before it ends.
        while Reader::accept(&listener).is_ok() {}
    });
    let (playing, out) = play(port);
    out.recv_timeout(BOUND).expect("the reader is served");
    let ended = playing.0.bus().unwrap().timed_pop_filtered(
        gst::ClockTime::try_from(BOUND).unwrap(),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    ended.expect("the end reaches the program");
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

async fn start(port: u16) -> (Arc<Engine>, Result<(), EngineError>) {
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
    let started = engine.start(request).await.map(|_| ());
    (engine, started)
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
async fn a_start_with_nobody_publishing_fails_at_its_limit() {
    let (listener, port) = gateway();
    let (closing, closed) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(reader) = Reader::accept(&listener) {
            let _ = closing.send(Instant::now());
            drop(reader);
        }
    });
    let started = Instant::now();
    let (_engine, refused) = start(port).await;
    let took = started.elapsed();
    let refused = refused.expect_err("nobody publishes").to_string();
    assert!(
        refused.contains("did not reach PLAYING within"),
        "{refused}"
    );
    assert!(took < Duration::from_secs(15), "{took:?}");
    let dials: Vec<_> = closed.try_iter().collect();
    assert!(dials.len() > 2, "it dials until then: {dials:?}");
    let paced = |pair: &[Instant]| pair[1] - pair[0] >= super::rtmp_reader::REDIAL_WAIT;
    assert!(dials.windows(2).all(paced), "and waits in between");
}
