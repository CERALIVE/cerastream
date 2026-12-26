use super::*;
use crate::engine::mic_routes::tests::Fixture;
use cerastream_ipc::messages::PictureShape;
use std::sync::atomic::AtomicU16;

// The isolated test process owns the listener and both caller connections.
pub(in crate::engine) static PORT: AtomicU16 = AtomicU16::new(0);

pub(in crate::engine) struct Publisher(gst::Pipeline);

impl Publisher {
    pub(in crate::engine) fn start(port: u16, media: &str) -> Self {
        Self::launch(port, media, |_| {})
    }

    pub(in crate::engine) fn launch(
        port: u16,
        media: &str,
        prepare: impl FnOnce(&gst::Element),
    ) -> Self {
        let pipeline = gst::parse::launch(&format!(
            "{media} ! mpegtsmux name=mux alignment=7 ! srtsink name=listener uri=srt://127.0.0.1:{port}?mode=listener wait-for-connection=false"
        )).unwrap().downcast::<gst::Pipeline>().unwrap();
        prepare(&pipeline.by_name("listener").unwrap());
        pipeline.set_state(gst::State::Playing).unwrap();
        assert_eq!(
            pipeline.state(gst::ClockTime::from_seconds(3)).1,
            gst::State::Playing
        );
        Self(pipeline)
    }

    /// Its listener refuses every reader until `published`, like the gateway without a publisher.
    pub(in crate::engine) fn later(port: u16, media: &str, published: &Arc<AtomicBool>) -> Self {
        let published = Arc::clone(published);
        Self::launch(port, media, move |sink| {
            sink.set_property("authentication", true);
            sink.connect("caller-connecting", false, move |_| {
                Some(published.load(Ordering::Acquire).to_value())
            });
        })
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.0.set_state(gst::State::Null).unwrap();
    }
}

fn stream() -> StartParams {
    let mut request = params("srt");
    request.picture_shape = Some(PictureShape::MatchFeed);
    request.resolution = Some("1920x1080".into());
    request
}

pub(in crate::engine) fn listener() -> (UdpSocket, u16) {
    gst::init().unwrap();
    let lease = UdpSocket::bind("127.0.0.2:0").unwrap();
    let port = lease.local_addr().unwrap().port();
    PORT.store(port, Ordering::Release);
    (lease, port)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn match_feed_rejects_sound_only_and_no_publisher_in_time() {
    if in_own_process("match_network::match_feed_rejects_sound_only_and_no_publisher_in_time") {
        return;
    }
    let (_lease, port) = listener();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    for sound in [false, true] {
        let _publisher =
            sound.then(|| Publisher::start(port, "audiotestsrc is-live=true ! opusenc"));
        let error = tokio::time::timeout(Duration::from_secs(5), engine.start(stream()))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(
            error.rpc_data(),
            Some(json!({"reason":"no-picture-to-match"})),
            "{error:?}"
        );
        assert!(engine.inner.lock().vacant());
    }
}

pub(in crate::engine) fn white(port: u16, width: u32, height: u32) -> Publisher {
    Publisher::start(port,&format!(
        "videotestsrc is-live=true pattern=white ! video/x-raw,format=I420,width={width},height={height},framerate=25/1 ! x264enc threads=2 tune=zerolatency speed-preset=ultrafast key-int-max=10 ! h264parse config-interval=-1"
    ))
}

#[test]
fn match_feed_rtmp_keeps_the_first_gop_after_waiting_for_a_keyframe() {
    gst::init().unwrap();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let mut request = params("rtmp");
    request.picture_shape = Some(PictureShape::MatchFeed);
    request.locked_size = Some("640x480".into());
    let session = engine.build_session(&request).unwrap();
    let switch = session.switch.as_ref().unwrap();
    // MediaMTX starts a new FLV timeline at zero, even if the reader waited
    // for the next keyframe longer than the switch's fallback timeout.
    let clock = gstreamer_check::TestClock::with_start_time(gst::ClockTime::from_mseconds(350));
    let frames = observe_switch(switch, &clock);
    let video = session.leg_pad("rtmp_localhost").unwrap();
    // Do not activate the real queue's streaming task: this test supplies
    // both the frames and their clock from one thread.
    video.peer().unwrap().unlink(video).unwrap();
    let publisher = gst::Pad::builder(gst::PadDirection::Src).build();
    publisher.set_active(true).unwrap();
    publisher.link(video).unwrap();
    let origin = crate::engine::network::RtmpOrigin::default();
    origin.align(switch, &publisher);
    clock.set_time(gst::ClockTime::from_mseconds(370));
    let sound = gst::Pad::builder(gst::PadDirection::Src).build();
    origin.align(switch, &sound);
    assert_eq!(sound.offset(), 350_000_000);
    assert_eq!(publisher.offset(), sound.offset());
    let black = session.leg_pad(STANDBY_LEG_ID).unwrap();
    let caps = "video/x-raw,format=I420,width=640,height=480,framerate=30/1"
        .parse()
        .unwrap();
    for pad in [black, &publisher] {
        let send = |event| {
            if pad.direction() == gst::PadDirection::Src {
                pad.push_event(event)
            } else {
                pad.send_event(event)
            }
        };
        assert!(send(gst::event::StreamStart::new(&pad.name())));
        assert!(send(gst::event::Caps::new(&caps)));
        assert!(send(gst::event::Segment::new(&gst::FormattedSegment::<
            gst::ClockTime,
        >::new())));
    }
    let push = |pad: &gst::Pad, pts| {
        let mut buffer = gst::Buffer::with_size(640 * 480 * 3 / 2).unwrap();
        buffer.get_mut().unwrap().set_pts(pts);
        if pad.direction() == gst::PadDirection::Src {
            pad.push(buffer).unwrap();
        } else {
            pad.chain(buffer).unwrap();
        }
    };
    push(black, gst::ClockTime::ZERO);
    let expected =
        [0, 33, 67, 100, 133, 167, 200, 233, 267, 300].map(gst::ClockTime::from_mseconds);
    for time in expected {
        clock.set_time(gst::ClockTime::from_mseconds(370) + time);
        push(&publisher, time);
    }
    switch.set_state(gst::State::Null).unwrap();
    assert_eq!(frames.try_iter().collect::<Vec<_>>(), expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn match_feed_first_frame_and_rotated_return_keep_the_program_size() {
    if in_own_process(
        "match_network::match_feed_first_frame_and_rotated_return_keep_the_program_size",
    ) {
        return;
    }
    let (_lease, port) = listener();
    let publisher = white(port, 320, 240);
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(NullTransport));
    let result = engine.start(stream()).await.unwrap();
    assert_eq!(result.locked_size.as_deref(), Some("1440x1080"));
    let engine = Arc::new(engine);
    let output = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .switch
        .as_ref()
        .unwrap()
        .static_pad("src")
        .unwrap();
    let (sent, mut frames) = tokio::sync::mpsc::channel(16);
    output
        .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            let caps = pad.current_caps().unwrap();
            let video = gstreamer_video::VideoInfo::from_caps(&caps).unwrap();
            let frame = info.buffer().unwrap().map_readable().unwrap();
            let mid = (video.height() / 2) as usize * video.stride()[0] as usize;
            let row = &frame[mid..mid + video.width() as usize];
            let _ = sent.try_send((
                video.width(),
                video.height(),
                [row[0], row[row.len() / 2], row[row.len() - 1]],
            ));
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    let mut ticks = tokio::time::interval(Duration::from_millis(50));
    let mut await_row = async |expected| {
        let mut last = None;
        tokio::time::timeout(BOUND, async {
            loop {
                let (w, h, row) = tokio::select! {
                    sample = frames.recv() => sample.unwrap(),
                    _ = ticks.tick() => {engine.network_ingest_tick();continue;}
                };
                assert_eq!((w, h), (1440, 1080));
                last = Some(row);
                if row == expected {
                    break;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("waiting for {expected:?}, last {last:?}"));
    };
    await_row([235; 3]).await;
    drop(publisher);
    await_row([16; 3]).await;
    let _rotated = white(port, 240, 320);
    await_row([16, 235, 16]).await;
    engine.stop(None).await.unwrap();
}
