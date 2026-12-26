//! H.265 published to the gateway over RTMP (CERALIVE/CeraUI#810).
//!
//! Like the one on the device, this gateway leaves H.265 out for an RTMP reader and serves
//! it over SRT. Its RTMP side is scripted, its SRT side is a real listener.

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};

use super::*;
use crate::engine::mic_routes::{tests::Fixture, CaptureRelease};
use crate::engine::network::gateway::{h265_over_srt, reader_for};
use crate::engine::srt_ingest_standby_tests::alone;
use crate::engine::srt_ingest_standby_tests::match_network::{listener, white, Publisher};
use cerastream_ipc::messages::{PictureShape, StartResult};
use cerastream_transport::ReconnectCancel;
use parking_lot::Mutex;

/// Where RTMP readers dial in a test process of its own. 0 leaves the device's port.
pub(in crate::engine) static PORT: AtomicU16 = AtomicU16::new(0);

const H265: &str = "videotestsrc is-live=true pattern=white \
    ! video/x-raw,format=I420,width=320,height=240,framerate=30/1 \
    ! x265enc tune=zerolatency speed-preset=ultrafast key-int-max=15 bitrate=500 \
    ! h265parse config-interval=-1";
const SOUND: &str = "audiotestsrc is-live=true ! opusenc";

/// Live sources let the muxer list the sound before the encoder has a picture, and `srtsink`
/// repeats that first list for every reader. The gateway always lists both.
fn h265_with_sound() -> String {
    format!("{SOUND} ! mux. {H265}").replace("is-live=true", "")
}

/// What the gateway answers every RTMP reader.
#[derive(Clone, Copy, Debug)]
enum Answer {
    /// A program with this `videocodecid`. 0 means it left the video out.
    Program(f64),
    /// Answers `play` and closes, for nobody publishing and for H.265 without sound.
    Closed,
    /// Accepts `play` and says nothing more.
    Silent,
}

fn in_own_process(test: &str) -> bool {
    alone(&format!("engine::network::rtmp_ingest_tests::h265::{test}"))
}

struct Rtmp {
    port: u16,
    answer: Arc<Mutex<Answer>>,
    dialed: mpsc::Receiver<()>,
    gateway: std::thread::JoinHandle<()>,
}

impl Rtmp {
    fn answering(answer: Answer) -> Self {
        let (listener, port) = gateway();
        PORT.store(port, Ordering::Release);
        let (dial, dialed) = mpsc::channel();
        let answer = Arc::new(Mutex::new(answer));
        let current = Arc::clone(&answer);
        let gateway = std::thread::spawn(move || {
            let mut readers = Vec::new();
            while let Ok(mut reader) = Reader::accept(&listener) {
                let answer = *current.lock();
                let _ = dial.send(());
                match answer {
                    Answer::Program(video) => {
                        reader.serve(&[]);
                        let key = |name: &str| text(name)[1..].to_vec();
                        let listed = [key("videocodecid"), number(video)].concat();
                        let sound = [key("audiocodecid"), number(10.0)].concat();
                        let body = [
                            text("@setDataFrame"),
                            text("onMetaData"),
                            [vec![3], listed, sound, vec![0, 0, 9]].concat(),
                        ];
                        reader.send(18, 0, &body.concat()).unwrap();
                        readers.push(reader);
                    }
                    Answer::Closed => {
                        reader.serve(&[]);
                        reader.0.shutdown(std::net::Shutdown::Write).unwrap();
                        readers.push(reader);
                    }
                    Answer::Silent => readers.push(reader),
                }
            }
        });
        Self {
            port,
            answer,
            dialed,
            gateway,
        }
    }

    fn wait_for_dials(&self, count: usize) {
        for _ in 0..count {
            self.dialed.recv_timeout(BOUND).expect("a reader dials");
        }
    }

    /// How often it was dialed.
    fn retire(self) -> usize {
        retire_gateway(self.port, self.gateway);
        self.dialed.try_iter().count()
    }
}

fn chosen() -> InputKind {
    reader_for(InputKind::RtmpLocalhost, None, None).unwrap()
}

#[test]
fn only_h265_that_rtmp_leaves_out_is_read_over_srt() {
    if in_own_process("only_h265_that_rtmp_leaves_out_is_read_over_srt") {
        return;
    }
    let with_sound = h265_with_sound();
    let h264 = "h264";
    for (answer, published, over_srt) in [
        (Answer::Program(0.0), Some(with_sound.as_str()), true),
        (Answer::Closed, Some(H265), true),
        // Everything else stays with the RTMP reader, whatever SRT would have.
        (Answer::Program(7.0), Some(H265), false),
        (Answer::Program(0.0), Some(SOUND), false),
        (Answer::Closed, Some(h264), false),
        (Answer::Closed, None, false),
    ] {
        let (_lease, port) = listener();
        let _publisher = published.map(|media| match media {
            "h264" => white(port, 320, 240),
            media => Publisher::start(port, media),
        });
        let rtmp = Rtmp::answering(answer);
        let expected = if over_srt {
            InputKind::SrtIngest { port: 4001 }
        } else {
            InputKind::RtmpLocalhost
        };
        assert_eq!(chosen(), expected, "{answer:?}, {published:?} over SRT");
        assert_eq!(open_sockets(rtmp.port), 0);
        rtmp.retire();
    }
}

fn h265_engine() -> (Fixture, Arc<Engine>) {
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(NullTransport));
    (fixture, Arc::new(engine))
}

type Seen = (String, Option<String>, Option<bool>);

/// The input on air, its codec, and whether a lost one returns by itself.
fn seen(engine: &Engine) -> Seen {
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    let status = session.capture_status();
    let auto_resume = status.and_then(|status| status.network_auto_resume);
    let codec = session.input_codec.lock().clone();
    (session.active.clone(), codec, auto_resume)
}

fn live(codec: &str) -> Seen {
    ("rtmp_localhost".to_string(), Some(codec.into()), None)
}

async fn until(engine: &Engine, what: &str, reached: impl Fn() -> bool) {
    let ticks = async {
        while !reached() {
            engine.network_ingest_tick();
            tokio::task::yield_now().await;
        }
    };
    let in_time = tokio::time::timeout(BOUND, ticks).await;
    in_time.unwrap_or_else(|_| panic!("never: {what}"));
}

/// The stream keeps the name and the state of an `rtmp` one, and its publisher may leave
/// and come back, as over SRT.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h265_published_over_rtmp_goes_on_air_and_comes_back() {
    if in_own_process("h265_published_over_rtmp_goes_on_air_and_comes_back") {
        return;
    }
    let (_lease, port) = listener();
    let publisher = Publisher::start(port, H265);
    let rtmp = Rtmp::answering(Answer::Program(0.0));
    let (_fixture, engine) = h265_engine();
    let started = engine.start(params("rtmp")).await;
    started.expect("the publisher is on air");
    assert_eq!(seen(&engine), live("h265"));
    drop(publisher);
    until(&engine, "black", || seen(&engine).0 == STANDBY_LEG_ID).await;
    assert_eq!(seen(&engine).2, Some(true), "it returns by itself");
    let _back = Publisher::start(port, H265);
    until(&engine, "back", || seen(&engine) == live("h265")).await;
    engine.stop(None).await.unwrap();
    rtmp.retire();
}

/// A Start that already waits when `media` is published over RTMP.
struct Early {
    engine: Arc<Engine>,
    started: Result<StartResult, EngineError>,
    publisher: Publisher,
    rtmp: Rtmp,
    _rest: (Fixture, std::net::UdpSocket),
}

impl Early {
    async fn start(request: StartParams, media: &str, answer: Answer) -> Self {
        let (lease, port) = listener();
        let published = Arc::new(AtomicBool::new(false));
        let publisher = Publisher::later(port, media, &published);
        let rtmp = Rtmp::answering(Answer::Closed);
        let (fixture, engine) = h265_engine();
        let starting = tokio::spawn({
            let engine = Arc::clone(&engine);
            async move { engine.start(request).await }
        });
        // One dial asks the gateway, the next one is of the reader that waits.
        rtmp.wait_for_dials(2);
        *rtmp.answer.lock() = answer;
        published.store(true, Ordering::Release);
        Self {
            started: starting.await.unwrap(),
            engine,
            publisher,
            rtmp,
            _rest: (fixture, lease),
        }
    }
}

/// Like H.264, it goes on air in the Start that waits for it. From there it is the same as
/// H.265 that was there before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h265_published_after_start_goes_on_air() {
    if in_own_process("h265_published_after_start_goes_on_air") {
        return;
    }
    let with_sound = h265_with_sound();
    for (media, answer) in [
        (with_sound.as_str(), Answer::Program(0.0)),
        // Without sound the gateway goes on closing every RTMP reader.
        (H265, Answer::Closed),
    ] {
        let early = Early::start(params("rtmp"), media, answer).await;
        let engine = &early.engine;
        early.started.expect("the Start waits for its publisher");
        assert_eq!(seen(engine), live("h265"), "{answer:?}");
        assert_eq!(open_sockets(early.rtmp.port), 0, "RTMP is given up");
        if media != H265 {
            let sound = || {
                let inner = engine.inner.lock();
                let pipeline = &inner.session.as_ref().unwrap().pipeline;
                let switch = pipeline.by_name("a_in_embedded_switch").unwrap();
                let used = switch.property::<Option<gst::Pad>>("active-pad");
                used.is_some_and(|pad| pad.property::<u32>("priority") == 0)
            };
            until(engine, "the publisher's sound", sound).await;
        }
        drop(early.publisher);
        until(engine, "black", || seen(engine).0 == STANDBY_LEG_ID).await;
        assert_eq!(seen(engine).2, Some(true), "it returns by itself");
        engine.stop(None).await.unwrap();
        early.rtmp.retire();
    }
}

/// The gateway has H.264 over SRT as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h264_published_after_start_stays_with_rtmp() {
    if in_own_process("h264_published_after_start_stays_with_rtmp") {
        return;
    }
    let (_lease, srt) = listener();
    let _publisher = white(srt, 320, 240);
    let (listener, port) = gateway();
    let (stop, stopped) = mpsc::channel::<()>();
    let served = std::thread::spawn(move || {
        let stream = pictures(30);
        for _ in 0..3 {
            Reader::accept(&listener).unwrap();
        }
        let mut reader = Reader::accept(&listener).unwrap();
        reader.serve_until(&stopped, &stream);
    });
    let (engine, started) = start(port).await;
    started.expect("the fourth dial is served");
    assert_eq!(seen(&engine), live("h264"));
    assert!(engine.inner.lock().session.as_ref().unwrap().srt.is_none());
    engine.stop(None).await.unwrap();
    drop(stop);
    served.join().unwrap();
}

fn match_feed() -> StartParams {
    let mut request = params("rtmp");
    request.picture_shape = Some(PictureShape::MatchFeed);
    request.resolution = Some("1920x1080".into());
    request
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn match_feed_follows_h265_published_after_start() {
    if in_own_process("match_feed_follows_h265_published_after_start") {
        return;
    }
    let early = Early::start(match_feed(), H265, Answer::Program(0.0)).await;
    let started = early.started.expect("its picture is measured");
    assert_eq!(started.locked_size.as_deref(), Some("1440x1080"));
    assert_eq!(seen(&early.engine), live("h265"));
    early.engine.stop(None).await.unwrap();
    early.rtmp.retire();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn match_feed_follows_h265_published_over_rtmp() {
    if in_own_process("match_feed_follows_h265_published_over_rtmp") {
        return;
    }
    let (_lease, port) = listener();
    let _publisher = Publisher::start(port, H265);
    let rtmp = Rtmp::answering(Answer::Program(0.0));
    let (_fixture, engine) = h265_engine();
    let started = engine.start(match_feed()).await.unwrap();
    assert_eq!(started.locked_size.as_deref(), Some("1440x1080"));
    engine.stop(None).await.unwrap();
    rtmp.retire();
}

/// Nobody publishes, and the gateway does not answer over SRT either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_ends_the_wait_for_a_publisher() {
    if in_own_process("a_stop_ends_the_wait_for_a_publisher") {
        return;
    }
    let (_lease, _port) = listener();
    let rtmp = Rtmp::answering(Answer::Closed);
    let (_fixture, engine) = h265_engine();
    Arc::clone(&engine).serving();
    let starting = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move { engine.start(params("rtmp")).await.map(|_| ()) }
    });
    // The third dial comes 250 ms after the second one was closed and SRT was asked.
    rtmp.wait_for_dials(3);
    stop_now(&engine).await;
    let refused = starting.await.unwrap();
    assert!(
        matches!(refused, Err(EngineError::StartCancelled)),
        "{refused:?}"
    );
    assert_eq!(open_sockets(rtmp.port), 0);
    rtmp.retire();
}

/// The gateway never ends a connection here, so whatever a Stop leaves behind stays.
#[test]
fn a_question_called_off_at_once_leaves_no_connection() {
    if in_own_process("a_question_called_off_at_once_leaves_no_connection") {
        return;
    }
    let (_lease, srt) = listener();
    let callers = Arc::new(AtomicUsize::new(0));
    let (came, left) = (Arc::clone(&callers), Arc::clone(&callers));
    let _publisher = Publisher::launch(srt, SOUND, |sink| {
        sink.connect("caller-added", false, move |_| {
            came.fetch_add(1, Ordering::AcqRel);
            None
        });
        sink.connect("caller-removed", false, move |_| {
            left.fetch_sub(1, Ordering::AcqRel);
            None
        });
    });
    let (rtmp, port) = gateway();
    PORT.store(port, Ordering::Release);
    let rtmp = Arc::new(rtmp);
    for _ in 0..4 {
        let rtmp = Arc::clone(&rtmp);
        std::thread::spawn(move || {
            let mut readers = Vec::new();
            loop {
                readers.extend(Reader::accept(&rtmp));
            }
        });
    }
    let owner = CaptureRelease::default();

    // A Stop that is there from the start calls the question off while it still connects.
    let stopped = Arc::new(ReconnectCancel::default());
    stopped.cancel();
    for _ in 0..200 {
        let over = Some(Arc::clone(&stopped));
        let asked = reader_for(InputKind::RtmpLocalhost, Some(&owner), over);
        assert!(matches!(asked, Err(EngineError::StartCancelled)));
        let asked = h265_over_srt(Arc::clone(&stopped));
        assert!(matches!(asked, Err(EngineError::StartCancelled)));
    }
    let open = || (open_sockets(port), callers.load(Ordering::Acquire));
    let end = Instant::now() + BOUND;
    while open() != (0, 0) {
        assert!(Instant::now() < end, "RTMP and SRT left open: {:?}", open());
        std::thread::yield_now();
    }
}

/// The gateway accepts the reader and never answers it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_ends_the_question_to_the_gateway() {
    if in_own_process("a_stop_ends_the_question_to_the_gateway") {
        return;
    }
    let (_lease, _port) = listener();
    let rtmp = Rtmp::answering(Answer::Silent);
    let (_fixture, engine) = h265_engine();
    // This direct caller needs the same Stop publication runner as IpcServer.
    Arc::clone(&engine).serving();
    let starting = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move { engine.start(params("rtmp")).await.map(|_| ()) }
    });
    rtmp.dialed
        .recv_timeout(BOUND)
        .expect("the gateway is asked");
    stop_now(&engine).await;
    let refused = starting.await.unwrap();
    assert!(
        matches!(refused, Err(EngineError::StartCancelled)),
        "{refused:?}"
    );
    assert_eq!(open_sockets(rtmp.port), 0);
    assert_eq!(rtmp.retire(), 0, "no other reader is built after a Stop");
}
