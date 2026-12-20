//! An SRT input whose publisher leaves goes to black and comes back by itself
//! (CERALIVE/CeraUI#812).
//!
//! A real engine session reads a real SRT listener. The picture is judged on the raw
//! frames that reach the encoder: the publisher sends white, standby is black.

use std::io::{BufRead, BufReader, Write};
use std::net::UdpSocket;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use cerastream_core::config::{AudioBackend, Config};
use cerastream_hal::HardwareKind;
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::CaptureState;
use cerastream_ipc::messages::{ChangeConfigParams, StartParams};
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};
use gstreamer::{self as gst, prelude::*};
use serde_json::json;

use super::hardware::VIDEO_SWITCH_NAME;
use super::network::srt_unit::{SrtInput, SrtUnit};
use super::platform_plan::PlatformPlan;
use super::srt_ingest_retry_tests::Gone;
use super::{Engine, LEG_B, STANDBY_LEG_ID};

const SRT_LEG: &str = "srt_port_4000";
/// Upper bound for an event that must happen; never a delay.
const BOUND: Duration = Duration::from_secs(30);

struct NullTransport;

impl Transport for NullTransport {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }
    fn send(&self, bytes: &[u8]) -> Result<usize, TransportError> {
        Ok(bytes.len())
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(TransportStats::default())
    }
    fn stop(&self) {}
}

#[derive(Clone, Copy)]
struct Media {
    h265: bool,
    sound: bool,
    /// Its first track list names only the sound, and every new reader gets that one first.
    video_listed_late: bool,
}

const H264_WITH_SOUND: Media = Media {
    h265: false,
    sound: true,
    video_listed_late: false,
};

struct Gateway {
    port: u16,
    publisher: Option<Child>,
}

impl Gateway {
    /// A free port can be taken before the listener binds it, so pick again.
    fn publishing() -> Self {
        Self::publishing_media(H264_WITH_SOUND)
    }

    fn publishing_media(media: Media) -> Self {
        gst::init().unwrap();
        // The same software decoder here and in CI.
        for factory in ["nvh264dec", "vulkanh264dec", "vah264dec"] {
            if let Some(factory) = gst::ElementFactory::find(factory) {
                factory.set_rank(gst::Rank::NONE);
            }
        }
        (0..5)
            .find_map(|_| {
                let port = UdpSocket::bind("127.0.0.1:0")
                    .unwrap()
                    .local_addr()
                    .unwrap()
                    .port();
                let mut gateway = Self {
                    port,
                    publisher: None,
                };
                gateway.publish(media).then_some(gateway)
            })
            .expect("no UDP port for the gateway")
    }

    fn publish(&mut self, media: Media) -> bool {
        let video = if media.h265 {
            "x265enc tune=zerolatency speed-preset=ultrafast key-int-max=15 bitrate=500 ! h265parse config-interval=-1"
        } else {
            "x264enc tune=zerolatency speed-preset=ultrafast key-int-max=15 bitrate=500 \
               ! video/x-h264,profile=constrained-baseline ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au"
        };
        let sound = if media.sound {
            "audiotestsrc is-live=true ! opusenc ! queue ! mux."
        } else {
            ""
        };
        let late = media.video_listed_late;
        let listed = if late { "" } else { "! mux." };
        let description = format!(
            "videotestsrc is-live=true pattern=white \
               ! video/x-raw,format=I420,width=320,height=180,framerate=30/1 \
               ! {video} ! valve name=video drop={late} ! queue name=listed {listed} {sound} \
             mpegtsmux name=mux alignment=7 ! valve name=media \
               ! srtsink uri=srt://127.0.0.1:{}?mode=listener wait-for-connection=false",
            self.port
        );
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", PUBLISHER_TEST])
            .env(PUBLISHER, description)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = BufReader::new(child.stdout.take().unwrap()).lines();
        let live = said
            .by_ref()
            .map(Result::unwrap)
            .find_map(|line| {
                line.ends_with(LIVE)
                    .then_some(true)
                    .or(line.ends_with(REFUSED).then_some(false))
            })
            .expect("the publisher process answers");
        // Kept draining, so the child never blocks on a full pipe.
        std::thread::spawn(move || said.for_each(drop));
        self.publisher = Some(child);
        if !live {
            self.leave();
        }
        live
    }

    fn send_media(&mut self, send: bool) {
        self.tell(if send { SEND } else { HOLD });
    }

    /// Reads until the first media arrives, which is when the publisher fixes its first list.
    fn sends_sound_alone(&self) {
        let reader = gst::parse::launch(&format!(
            "srtsrc uri=srt://127.0.0.1:{} ! fakesink name=sink signal-handoffs=true",
            self.port
        ))
        .unwrap();
        let (seen, first) = mpsc::channel();
        let sink = reader.downcast_ref::<gst::Bin>().unwrap().by_name("sink");
        sink.unwrap().connect("handoff", false, move |_| {
            let _ = seen.send(());
            None
        });
        reader.set_state(gst::State::Playing).unwrap();
        let heard = (0..20).all(|_| first.recv_timeout(BOUND).is_ok());
        reader.set_state(gst::State::Null).unwrap();
        let gone = Gone::watch(reader.downcast_ref().unwrap());
        drop(reader);
        drop(gone);
        assert!(heard, "the publisher sends its sound alone");
    }

    fn tell(&mut self, command: &str) {
        let publisher = self.publisher.as_mut().unwrap();
        writeln!(publisher.stdin.as_mut().unwrap(), "{command}").unwrap();
    }

    fn leave(&mut self) {
        if let Some(mut publisher) = self.publisher.take() {
            // The end of its input asks it to close its stream.
            drop(publisher.stdin.take());
            publisher.wait().unwrap();
        }
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.leave();
    }
}

const PUBLISHER: &str = "CERASTREAM_TEST_SRT_PUBLISHER";
const PUBLISHER_TEST: &str = "engine::srt_ingest_standby_tests::publisher_process";
const LIVE: &str = "publisher live";
const REFUSED: &str = "publisher refused";
const SEND: &str = "send";
const HOLD: &str = "hold";
const LIST_VIDEO: &str = "list video";

/// Started by `Gateway`: on a device the gateway is another program with its own libsrt.
#[test]
fn publisher_process() {
    let Ok(description) = std::env::var(PUBLISHER) else {
        return;
    };
    gst::init().unwrap();
    let publisher = gst::parse::launch(&description).unwrap();
    let publisher = publisher.downcast::<gst::Pipeline>().unwrap();
    let _gone = Gone::watch(&publisher);
    let live = publisher.set_state(gst::State::Playing).is_ok();
    println!("{}", if live { LIVE } else { REFUSED });
    if live {
        let media = publisher.by_name("media").unwrap();
        for command in std::io::stdin().lines().map(Result::unwrap) {
            if command == LIST_VIDEO {
                let mux = publisher.by_name("mux").unwrap();
                publisher.by_name("listed").unwrap().link(&mux).unwrap();
                let video = publisher.by_name("video").unwrap();
                video.set_property("drop", false);
            } else {
                media.set_property("drop", command == HOLD);
            }
        }
    }
    publisher.set_state(gst::State::Null).unwrap();
    drop(publisher);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Picture {
    Publisher,
    Black,
    Pattern,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sound {
    Tone,
    Silence,
}

struct Program {
    engine: Arc<Engine>,
    pictures: mpsc::Receiver<Picture>,
    sounds: mpsc::Receiver<Sound>,
    /// How long after its timestamp each picture reached the encoder, in ms.
    delays: mpsc::Receiver<i64>,
    done: Arc<AtomicBool>,
    ticks: Option<std::thread::JoinHandle<()>>,
    _gone: Gone,
}

fn wait_for<T: PartialEq + std::fmt::Debug>(seen: &mpsc::Receiver<T>, expected: &T, why: &str) {
    let deadline = std::time::Instant::now() + BOUND;
    let mut last = None;
    while last.as_ref() != Some(expected) {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match seen.recv_timeout(left) {
            Ok(next) if !left.is_zero() => last = Some(next),
            _ => panic!("the encoder never received {expected:?}, last {last:?}: {why}"),
        }
    }
}

impl Program {
    async fn start(gateway: &Gateway) -> Self {
        let program = Self::try_start(gateway.port)
            .await
            .expect("SRT starts on a publisher");
        program.wait_for(Picture::Publisher, "the publisher is live");
        program
    }

    async fn try_start(port: u16) -> Result<Self, EngineError> {
        let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
        let params: StartParams = serde_json::from_value(json!({
            "pipeline": "srt",
            "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
            "bitrate": {"min_bitrate": 500, "max_bitrate": 2000, "balancer": "fixed"},
            "audio": {"codec": "opus"}
        }))
        .unwrap();
        let (picture, pictures) = mpsc::channel();
        let (sound, sounds) = mpsc::channel();
        let (delay, delays) = mpsc::channel();
        let (owner, build) = (Arc::downgrade(&engine), params.clone());
        engine.set_test_session_factory(Arc::new(move || {
            let engine = owner.upgrade().expect("engine owns its factory");
            let mut session =
                engine.build_session_with_audio_backend(&build, AudioBackend::Alsa)?;
            session.transport = Arc::new(NullTransport);
            session.srt.as_mut().expect("an SRT input").retarget(port);
            let (picture, delay) = (picture.clone(), delay.clone());
            session
                .pipeline
                .by_name(VIDEO_SWITCH_NAME)
                .and_then(|switch| switch.static_pad("src"))
                .expect("program switch")
                .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                    let buffer = info.buffer().unwrap();
                    let segment = pad.sticky_event::<gst::event::Segment>(0).unwrap();
                    let segment = segment.segment().downcast_ref::<gst::ClockTime>().unwrap();
                    let stamp = segment.to_running_time(buffer.pts().unwrap()).unwrap();
                    let now = pad
                        .parent_element()
                        .unwrap()
                        .current_running_time()
                        .unwrap();
                    let _ = delay.send(now.mseconds() as i64 - stamp.mseconds() as i64);
                    let frame = buffer.map_readable().unwrap();
                    let luma = &frame[..4096];
                    let mean = luma.iter().map(|y| u32::from(*y)).sum::<u32>() / 4096;
                    let _ = picture.send(match mean {
                        200.. => Picture::Publisher,
                        ..32 => Picture::Black,
                        _ => Picture::Pattern,
                    });
                    gst::PadProbeReturn::Ok
                });
            let sound = sound.clone();
            session
                .pipeline
                .by_name("a_in_embedded_switch")
                .and_then(|switch| switch.static_pad("src"))
                .expect("program sound")
                .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    let samples = info.buffer().unwrap().map_readable().unwrap();
                    let loud = samples
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 1000);
                    let _ = sound.send(if loud { Sound::Tone } else { Sound::Silence });
                    gst::PadProbeReturn::Ok
                });
            Ok(session)
        }));
        engine.start(params).await?;
        let _gone = Gone::watch(&engine.inner.lock().session.as_ref().unwrap().pipeline);
        let done = Arc::new(AtomicBool::new(false));
        let ticks = std::thread::spawn({
            let (engine, done) = (Arc::clone(&engine), Arc::clone(&done));
            move || {
                while !done.load(Ordering::Acquire) {
                    engine.capture_rebind_tick();
                    engine.network_ingest_tick();
                    std::thread::park_timeout(Duration::from_millis(50));
                }
            }
        });
        Ok(Self {
            engine,
            pictures,
            sounds,
            delays,
            done,
            ticks: Some(ticks),
            _gone,
        })
    }

    fn wait_for(&self, expected: Picture, why: &str) {
        wait_for(&self.pictures, &expected, why);
    }

    fn wait_for_sound(&self, expected: Sound, why: &str) {
        wait_for(&self.sounds, &expected, why);
    }

    fn wait_until(&self, why: &str, done: impl Fn(&super::Session) -> bool) {
        let deadline = std::time::Instant::now() + BOUND;
        while !done(self.engine.inner.lock().session.as_ref().unwrap()) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            // Every frame is a chance to look again; frames never stop.
            self.pictures
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("never happened: {why}"));
        }
    }

    fn forget_pictures(&self) {
        while self.pictures.try_recv().is_ok() {}
    }

    fn in_session<T>(&self, read: impl FnOnce(&super::Session) -> T) -> T {
        read(self.engine.inner.lock().session.as_ref().unwrap())
    }

    fn change_session<T>(&self, change: impl FnOnce(&mut super::Session) -> T) -> T {
        change(self.engine.inner.lock().session.as_mut().unwrap())
    }

    fn unit(&self) -> SrtUnit {
        self.in_session(|session| session.srt.as_ref().unwrap().unit())
    }

    fn offered(&self) -> bool {
        self.in_session(|session| {
            let targets = session.switch_targets();
            targets.iter().any(|target| target.input_id == SRT_LEG)
        })
    }

    async fn switch(&self, id: &str) -> Result<(), EngineError> {
        let params = serde_json::from_value(json!({"input_id": id, "mode": "manual"})).unwrap();
        self.engine.switch_input(params).await.map(|_| ())
    }

    async fn apply_is_refused(&self) {
        let change = ChangeConfigParams {
            resolution: Some("1280x720".into()),
            ..Default::default()
        };
        let refused = self.engine.change_config(change).await;
        assert!(
            matches!(&refused, Err(EngineError::ParamsInvalid(why)) if why.starts_with("srt-input-unavailable:")),
            "{refused:?}"
        );
    }

    fn auto_resume(&self) -> Option<bool> {
        self.in_session(|session| session.capture_status().unwrap().network_auto_resume)
    }

    fn active(&self) -> (String, Option<CaptureState>) {
        let inner = self.engine.inner.lock();
        let session = inner.session.as_ref().expect("the session stays up");
        let capture = session.active_encode().capture;
        (session.active.clone(), capture.map(|capture| capture.state))
    }

    async fn stop(mut self) {
        self.end_ticks();
        self.engine.stop(None).await.unwrap();
    }

    fn end_ticks(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(ticks) = self.ticks.take() {
            ticks.thread().unpark();
            ticks.join().unwrap();
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        self.end_ticks();
        // Only a failed test still has a session here.
        let session = self.engine.inner.lock().session.take();
        if let Some(session) = session {
            let _ = session.pipeline.set_state(gst::State::Null);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_publisher_that_leaves_is_covered_by_black_and_comes_back() {
    let mut gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    program.wait_for_sound(Sound::Tone, "the publisher is live");

    gateway.leave();
    program.wait_for(Picture::Black, "the publisher left");
    program.wait_for_sound(Sound::Silence, "the publisher left");
    assert_eq!(
        program.active(),
        (STANDBY_LEG_ID.to_string(), Some(CaptureState::Standby))
    );
    assert_eq!(program.auto_resume(), Some(true));

    assert!(gateway.publish(H264_WITH_SOUND));
    program.wait_for(Picture::Publisher, "the publisher returned");
    program.wait_for_sound(Sound::Tone, "the publisher returned");
    assert_eq!(
        program.active(),
        (SRT_LEG.to_string(), Some(CaptureState::Normal))
    );
    assert_eq!(program.auto_resume(), None);
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_pictures_are_not_sent_ahead_of_the_rest() {
    let gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    let delays: Vec<i64> = (0..60)
        .map(|_| program.delays.recv_timeout(BOUND).unwrap())
        .collect();
    // A slow host only adds delay, so the least of the later ones is the configured one.
    let settled = *delays[30..].iter().min().unwrap();
    assert!(delays[0] >= settled - 100, "{delays:?}");
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connected_publisher_that_sends_nothing_is_covered_too() {
    let mut gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    gateway.send_media(false);
    program.wait_for(Picture::Black, "the publisher went silent");
    gateway.send_media(true);
    program.wait_for(Picture::Publisher, "the publisher sends again");
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_publisher_returns_with_another_codec() {
    let mut gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    let codec = || program.in_session(|session| session.active_encode().input_codec);
    assert_eq!(codec().as_deref(), Some("h264"));
    gateway.leave();
    program.wait_for(Picture::Black, "the publisher left");
    assert!(gateway.publish(Media {
        h265: true,
        sound: true,
        video_listed_late: false,
    }));
    program.wait_for(Picture::Publisher, "the publisher returned in H.265");
    assert_eq!(codec().as_deref(), Some("h265"));
    program.stop().await;
}

/// Such a publisher repeats its outdated list to every reader that connects.
#[tokio::test(flavor = "multi_thread")]
async fn a_publisher_that_lists_its_video_late_is_not_reconnected_forever() {
    let mut gateway = Gateway::publishing_media(Media {
        video_listed_late: true,
        ..H264_WITH_SOUND
    });
    gateway.sends_sound_alone();
    gateway.tell(LIST_VIDEO);
    let program = Program::start(&gateway).await;
    let unit = program.unit();
    program.wait_for_sound(Sound::Tone, "the sound follows its new track");
    for _ in 0..90 {
        let picture = program.pictures.recv_timeout(BOUND).unwrap();
        assert_eq!(picture, Picture::Publisher);
    }
    assert_eq!(
        program.unit(),
        unit,
        "nothing was lost, so nothing is replaced"
    );
    let replaced = unit
        .iterate_elements()
        .into_iter()
        .map(Result::unwrap)
        .find(|element| {
            element.name().starts_with("srt_audio_")
                && element.name().ends_with("_queue")
                && !element.static_pad("sink").unwrap().is_linked()
        })
        .expect("the replaced sound track");
    gst::element_error!(replaced, gst::StreamError::Failed, ("a late error"));
    while program.sounds.try_recv().is_ok() {}
    for _ in 0..200 {
        let sound = program.sounds.recv_timeout(BOUND).unwrap();
        assert_eq!(sound, Sound::Tone, "the new track is not blamed");
    }
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_publisher_returns_with_its_sound_removed_and_added() {
    let silent = Media {
        h265: false,
        sound: false,
        video_listed_late: false,
    };
    let mut gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    for (media, sound) in [(silent, Sound::Silence), (H264_WITH_SOUND, Sound::Tone)] {
        gateway.leave();
        program.wait_for(Picture::Black, "the publisher left");
        assert!(gateway.publish(media));
        program.wait_for(Picture::Publisher, "the publisher returned");
        program.wait_for_sound(sound, "the publisher returned");
    }
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_publisher_without_sound_starts_and_keeps_a_silent_track() {
    let gateway = Gateway::publishing_media(Media {
        h265: false,
        sound: false,
        video_listed_late: false,
    });
    let program = Program::start(&gateway).await;
    program.wait_for_sound(Sound::Silence, "the publisher has no sound");
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_error_or_changed_track_list_replaces_the_input_and_nothing_else() {
    let gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    let element = |unit: &SrtUnit, factory: &str| {
        let mut elements = unit.iterate_recurse().into_iter().map(Result::unwrap);
        elements
            .find(|element| element.factory().is_some_and(|f| f.name() == factory))
            .unwrap()
    };
    for change in ["error", "tracks", "eos"] {
        let old = program.unit();
        match change {
            "error" => {
                let reader = element(&old, "srtsrc");
                gst::element_error!(reader, gst::ResourceError::Read, ("the reader failed"));
            }
            "tracks" => {
                SrtUnit::announce(
                    &old,
                    "video_0_0041",
                    &gst::Caps::builder("video/x-h264").build(),
                );
            }
            _ => {
                let video = old.static_pad("video").unwrap();
                let target = video.downcast::<gst::GhostPad>().unwrap().target().unwrap();
                target.push_event(gst::event::Eos::new());
            }
        }
        program.wait_for(Picture::Black, change);
        program.wait_for(Picture::Publisher, change);
        assert_ne!(program.unit(), old, "{change}");
        let released = old.downgrade();
        drop(old);
        program.wait_until("the replaced input is released", |_| {
            released.upgrade().is_none()
        });
    }
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sound_nobody_can_decode_never_takes_the_picture() {
    let gateway = Gateway::publishing();
    let decoder = gst::ElementFactory::find("opusdec").unwrap();
    decoder.set_rank(gst::Rank::NONE);
    let program = Program::start(&gateway).await;
    program.wait_for_sound(Sound::Silence, "the sound cannot be decoded");
    let unit = program.unit();
    // Longer than a loss takes, counted in the frames that would be missing.
    for _ in 0..90 {
        let picture = program.pictures.recv_timeout(BOUND).unwrap();
        assert_eq!(picture, Picture::Publisher);
    }
    assert_eq!(program.unit(), unit, "the input was not replaced");
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_switch_by_hand_ends_standby_and_a_lost_input_is_not_offered() {
    let mut gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    let bounds = || program.in_session(|session| session.bounds.get());
    let configured = bounds();
    assert!(program.offered());

    gateway.leave();
    program.wait_for(Picture::Black, "the publisher left");
    assert_ne!(bounds(), configured, "standby clamps the bitrate");
    assert!(!program.offered());
    assert!(matches!(
        program.switch(SRT_LEG).await,
        Err(EngineError::DeviceNotFound(_))
    ));

    program.switch(LEG_B.0).await.unwrap();
    assert_eq!(bounds(), configured);
    let since = program.in_session(|session| session.standby_since);
    assert_eq!(since, None);

    assert!(gateway.publish(H264_WITH_SOUND));
    program.wait_until("the input is offered again", |session| {
        let targets = session.switch_targets();
        targets.iter().any(|target| target.input_id == SRT_LEG)
    });
    assert_eq!(
        program.active(),
        (LEG_B.0.to_string(), Some(CaptureState::Normal)),
        "the operator's choice stays on air"
    );
    program.forget_pictures();
    program.switch(SRT_LEG).await.unwrap();
    program.wait_for(Picture::Publisher, "the operator went back");
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_loss_off_air_changes_nothing_on_air() {
    let mut gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    program.switch(LEG_B.0).await.unwrap();
    program.wait_for(Picture::Pattern, "the operator chose a pattern");
    let configured = program.in_session(|session| session.bounds.get());

    gateway.leave();
    program.wait_until("the loss is noticed", |session| {
        session.srt.as_ref().unwrap().is_lost()
    });
    assert_eq!(program.active().0, LEG_B.0);
    assert_eq!(
        program.in_session(|session| session.bounds.get()),
        configured
    );
    program.apply_is_refused().await;
    assert_eq!(program.active().0, LEG_B.0);
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_apply_during_a_loss_is_refused_and_the_stream_stays_up() {
    let mut gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    assert!(program.in_session(|session| session.gate_sample().playing));
    gateway.leave();
    program.wait_for(Picture::Black, "the publisher left");
    assert!(
        !program.in_session(|session| session.gate_sample().playing),
        "black proves nothing about a config"
    );
    program.apply_is_refused().await;
    assert_eq!(program.active().0, STANDBY_LEG_ID);
    assert!(gateway.publish(H264_WITH_SOUND));
    program.wait_for(Picture::Publisher, "the publisher returned");
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_with_nobody_publishing_fails_within_its_limit() {
    let mut gateway = Gateway::publishing();
    gateway.leave();
    let started = std::time::Instant::now();
    let refused = Program::try_start(gateway.port).await.map(|_| ());
    assert!(refused.is_err(), "silence and black are not a publisher");
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_wins_over_a_loss_and_its_rebuild() {
    let mut gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    gateway.leave();
    program.wait_for(Picture::Black, "the publisher left");
    // The tick that chose black is now replacing the input.
    program.stop().await;
}

#[test]
fn a_ten_minute_gap_is_not_filled_with_copies() {
    gst::init().unwrap();
    let pipeline = gst::Pipeline::new();
    let switch = gst::ElementFactory::make("fallbackswitch").build().unwrap();
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()
        .unwrap();
    pipeline.add_many([&switch, &sink]).unwrap();
    switch.link(&sink).unwrap();
    let caps = "video/x-raw,format=I420,width=320,height=180,framerate=30/1";
    let (head, pad) = super::network::build_network_video_branch(
        &pipeline,
        &switch,
        &caps.parse().unwrap(),
        0,
        PlatformPlan::new(HardwareKind::Generic),
    )
    .unwrap();
    let source = gst::ElementFactory::make("appsrc")
        .property_from_str("format", "time")
        .property("caps", caps.parse::<gst::Caps>().unwrap())
        .build()
        .unwrap();
    pipeline.add(&source).unwrap();
    source.static_pad("src").unwrap().link(&head).unwrap();
    let (frame, frames) = mpsc::channel();
    let rate = pad.peer().unwrap();
    rate.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let _ = frame.send(info.buffer().unwrap().pts().unwrap());
        gst::PadProbeReturn::Drop
    });
    pipeline.set_state(gst::State::Playing).unwrap();
    for at in [5000, 5033, 5066, 605_000, 605_033, 605_066, 605_100] {
        let mut buffer = gst::Buffer::with_size(320 * 180 * 3 / 2).unwrap();
        let buffer_mut = buffer.get_mut().unwrap();
        buffer_mut.set_pts(gst::ClockTime::from_mseconds(at));
        buffer_mut.set_duration(gst::ClockTime::from_mseconds(33));
        assert_eq!(
            source.emit_by_name::<gst::FlowReturn>("push-buffer", &[&buffer]),
            gst::FlowReturn::Ok
        );
    }
    let mut count = 0;
    while frames.recv_timeout(BOUND).expect("the picture resumes")
        < gst::ClockTime::from_seconds(605)
    {
        count += 1;
        assert!(count < 60, "the gap was filled");
    }
    pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn the_input_passes_the_rk3588_audit() {
    gst::init().unwrap();
    let pipeline = gst::Pipeline::new();
    let audit = cerastream_core::graph::Rk3588PipelineAudit::install(&pipeline);
    let unit = SrtUnit::build(&SrtInput {
        port: 4001,
        plan: PlatformPlan::new(HardwareKind::Rk3588),
        audio: true,
        codec: None,
        refuse_start: Default::default(),
    })
    .unwrap();
    pipeline.add(&unit).unwrap();
    SrtUnit::announce(&unit, "video_0_0041", &"video/x-h264".parse().unwrap());
    audit.violation().unwrap();
    pipeline.set_state(gst::State::Null).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_input_that_fails_to_start_again_is_tried_until_it_does() {
    let mut gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    program.in_session(|session| session.srt.as_ref().unwrap().refuse_next_start());
    gateway.leave();
    program.wait_for(Picture::Black, "the publisher left");
    assert!(gateway.publish(H264_WITH_SOUND));
    program.wait_for(Picture::Publisher, "the second attempt worked");
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_short_return_is_a_new_loss_with_a_new_input() {
    let mut gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    gateway.leave();
    program.wait_for(Picture::Black, "the publisher left");
    program.wait_until("the input is rebuilt", |session| {
        !session.srt.as_ref().unwrap().is_rebuilding()
    });
    let (waiting, flow) = program.in_session(|session| {
        let srt = session.srt.as_ref().unwrap();
        (srt.unit(), srt.flow())
    });
    assert!(gateway.publish(H264_WITH_SOUND));
    flow.wait_first(std::time::Instant::now() + BOUND, || Ok(()))
        .unwrap();
    gateway.send_media(false);
    program.wait_until("the short return is over", |session| {
        session.srt.as_ref().unwrap().unit() != waiting
    });
    assert_eq!(program.active().0, STANDBY_LEG_ID);
    gateway.send_media(true);
    program.wait_for(Picture::Publisher, "the publisher stays this time");
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_input_that_ends_before_its_first_picture_is_replaced() {
    let mut gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    gateway.leave();
    program.wait_for(Picture::Black, "the publisher left");
    program.wait_until("the input is rebuilt", |session| {
        !session.srt.as_ref().unwrap().is_rebuilding()
    });
    let waiting = program.unit();
    let video = waiting.static_pad("video").unwrap();
    video.push_event(gst::event::Eos::new());
    program.wait_until("the ended input is replaced", |session| {
        session.srt.as_ref().unwrap().unit() != waiting
    });
    assert!(gateway.publish(H264_WITH_SOUND));
    program.wait_for(Picture::Publisher, "the publisher returned");
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_switch_back_is_tried_again() {
    let mut gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    gateway.leave();
    program.wait_for(Picture::Black, "the publisher left");
    let switch = program.change_session(|session| session.switch.take());
    assert!(gateway.publish(H264_WITH_SOUND));
    let flow = program.in_session(|session| session.srt.as_ref().unwrap().flow());
    flow.wait_first(std::time::Instant::now() + BOUND, || Ok(()))
        .unwrap();
    // Two seconds of frames: the input is long steady, and every switch was refused.
    for _ in 0..60 {
        assert_eq!(
            program.pictures.recv_timeout(BOUND).unwrap(),
            Picture::Black
        );
    }
    assert_eq!(program.active().0, STANDBY_LEG_ID);
    program.change_session(|session| session.switch = switch);
    program.wait_for(Picture::Publisher, "the switch works again");
    program.stop().await;
}
