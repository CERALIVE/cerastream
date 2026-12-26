//! H.265 published to the gateway over RTMP (CERALIVE/CeraUI#810).
//!
//! Like the one on the device, this gateway leaves H.265 out for an RTMP reader and serves
//! it over SRT. Its RTMP side is scripted, its SRT side is a real listener.

use std::sync::atomic::{AtomicU16, Ordering};

use super::*;
use crate::engine::mic_routes::tests::Fixture;
use crate::engine::network::gateway::reader_for;
use crate::engine::srt_ingest_standby_tests::alone;
use crate::engine::srt_ingest_standby_tests::match_network::{listener, white, Publisher};
use cerastream_ipc::messages::PictureShape;

/// Where RTMP readers dial in a test process of its own. 0 leaves the device's port.
pub(in crate::engine) static PORT: AtomicU16 = AtomicU16::new(0);

const H265: &str = "videotestsrc is-live=true pattern=white \
    ! video/x-raw,format=I420,width=320,height=240,framerate=30/1 \
    ! x265enc tune=zerolatency speed-preset=ultrafast key-int-max=15 bitrate=500 \
    ! h265parse config-interval=-1";
const SOUND: &str = "audiotestsrc is-live=true ! opusenc";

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
    dialed: mpsc::Receiver<()>,
    gateway: std::thread::JoinHandle<()>,
}

impl Rtmp {
    fn answering(answer: Answer) -> Self {
        let (listener, port) = gateway();
        PORT.store(port, Ordering::Release);
        let (dial, dialed) = mpsc::channel();
        let gateway = std::thread::spawn(move || {
            let mut readers = Vec::new();
            while let Ok(mut reader) = Reader::accept(&listener) {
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
            dialed,
            gateway,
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
    // Live sources let the muxer list the sound before the encoder has a picture. The gateway
    // always lists both.
    let with_sound = format!("{SOUND} ! mux. {H265}").replace("is-live=true", "");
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
    let seen = || {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let auto_resume = session.capture_status().unwrap().network_auto_resume;
        let codec = session.input_codec.lock().clone();
        (session.active.clone(), codec, auto_resume)
    };
    let live = ("rtmp_localhost".to_string(), Some("h265".into()), None);
    assert_eq!(seen(), live);

    let until = async |shown: &str| {
        let ticks = async {
            while seen().0 != shown {
                engine.network_ingest_tick();
                tokio::task::yield_now().await;
            }
        };
        let shown_in_time = tokio::time::timeout(BOUND, ticks).await;
        shown_in_time.unwrap_or_else(|_| panic!("never shown: {shown}"));
    };
    drop(publisher);
    until(STANDBY_LEG_ID).await;
    assert_eq!(seen().2, Some(true), "it returns by itself");
    let _back = Publisher::start(port, H265);
    until("rtmp_localhost").await;
    assert_eq!(seen(), live);
    engine.stop(None).await.unwrap();
    rtmp.retire();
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
    let mut request = params("rtmp");
    request.picture_shape = Some(PictureShape::MatchFeed);
    request.resolution = Some("1920x1080".into());
    let started = engine.start(request).await.unwrap();
    assert_eq!(started.locked_size.as_deref(), Some("1440x1080"));
    engine.stop(None).await.unwrap();
    rtmp.retire();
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
