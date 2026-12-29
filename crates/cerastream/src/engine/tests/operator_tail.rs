use super::*;
use gstreamer_app::AppSrc;
use parking_lot::Mutex;

const GROUP: usize = 7 * 188;
const LIMIT: Duration = Duration::from_secs(5);

struct Wire {
    first: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<mpsc::Receiver<()>>,
    bytes: Mutex<Vec<u8>>,
    failure: Option<TransportError>,
    attempts: AtomicUsize,
}

impl Transport for Wire {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }

    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        let first = self.first.lock().take();
        if let Some(first) = first {
            first.send(()).unwrap();
            self.release.lock().recv_timeout(LIMIT).unwrap();
        } else {
            self.attempts.fetch_add(1, Ordering::Relaxed);
            if let Some(error) = &self.failure {
                return Err(error.clone());
            }
        }
        self.bytes.lock().extend_from_slice(payload);
        Ok(payload.len())
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(TransportStats::default())
    }

    fn stop(&self) {}
}

fn graph(wire: Arc<Wire>) -> Session {
    let s = Session::fake(wire);
    let caps = gst::Caps::builder("video/x-h264")
        .field("stream-format", "byte-stream")
        .field("alignment", "au")
        .build();
    let src = AppSrc::builder()
        .name("input")
        .caps(&caps)
        .is_live(true)
        .format(gst::Format::Time)
        .build();
    let mux = gst::ElementFactory::make("mpegtsmux")
        .property("alignment", 7i32)
        .build()
        .unwrap();
    s.program_sink.set_property("async", false);
    s.pipeline
        .add_many([src.upcast_ref(), &mux, &s.program_sink])
        .unwrap();
    src.static_pad("src")
        .unwrap()
        .link(&mux.request_pad_simple("sink_65").unwrap())
        .unwrap();
    mux.link(&s.program_sink).unwrap();
    crate::engine::pipeline::attach_appsink(
        &s.program_sink,
        Arc::clone(&s.egress.ring),
        Arc::clone(&s.produced),
        s.origin,
    )
    .unwrap();
    s
}

async fn stopped(extra: Option<Vec<u8>>, failure: Option<TransportError>) -> Arc<Wire> {
    stop_with_repeat(extra, failure, None).await
}

async fn stop_with_repeat(
    extra: Option<Vec<u8>>,
    failure: Option<TransportError>,
    repeat: Option<&str>,
) -> Arc<Wire> {
    let (engine, _, server) = setup();
    let (first, entered) = oneshot::channel();
    let (release, held) = mpsc::sync_channel(1);
    let wire = Arc::new(Wire {
        first: Mutex::new(Some(first)),
        release: Mutex::new(held),
        bytes: Mutex::default(),
        failure,
        attempts: AtomicUsize::new(0),
    });
    engine.set_test_session_factory(Arc::new({
        let link = Arc::clone(&wire);
        let reduced = extra.is_some();
        move || {
            let mut session = graph(Arc::clone(&link));
            if reduced {
                session.transport_cfg.payload_size = 6 * 188;
            }
            Ok(session)
        }
    }));
    let mut owner = Peer::connect(&server).await;
    let id = start_scoped(&mut owner).await;
    let (mut observer, live) = observe(&server).await;
    assert_view(&live, "streaming", Some(&id), false);
    let mut stop = Peer::connect(&server).await;
    let (src, count, media) = {
        let inner = engine.inner.lock();
        let s = inner.session.as_ref().unwrap();
        let src = s
            .pipeline
            .by_name("input")
            .unwrap()
            .downcast::<AppSrc>()
            .unwrap();
        (src, Arc::clone(&s.produced), s.egress.clone())
    };
    let muxed = extra.is_none();
    if let Some(bytes) = extra {
        for group in bytes.chunks(GROUP) {
            media.ring.push(group, 0);
        }
    } else {
        // Five video packets fit after PAT and PMT. The mux holds the remaining
        // six until Stop sends EOS, after the first offer has crossed admission.
        let mut buffer = gst::Buffer::from_slice(picture());
        buffer.make_mut().set_pts(gst::ClockTime::ZERO);
        src.push_buffer(buffer).unwrap();
    }
    timeout(LIMIT, entered).await.unwrap().unwrap();
    if muxed {
        assert_eq!(count.load(Ordering::Acquire), 1);
    }
    stop.send("stop", json!({"attempt_id":id,"cause":"operator"}))
        .await;
    let matched = until(&mut observer, |f| f["stop_cause"] == "operator").await;
    let original = *media.operator_stop.lock();
    if let Some(cause) = repeat {
        if matched["state"] != "stopping" {
            until(&mut observer, |f| f["state"] == "stopping").await;
        }
        // The runner transfers custody under the same lock as the state edge.
        {
            let inner = engine.inner.lock();
            assert!(inner.session.is_none());
            let slot = inner.retiring.as_ref().unwrap();
            assert_eq!(json!(slot.retained_id().unwrap()), id);
        }
        let again = owner
            .call("stop", json!({"attempt_id":id,"cause":cause}))
            .await;
        assert_eq!(again["result"]["outcome"], "retiring");
    }
    let after = *media.operator_stop.lock();
    release.send(()).unwrap();
    assert_eq!(stop.next().await["result"]["outcome"], "released");
    assert_end(&view(&server).await, &id, "released", "operator");
    if muxed {
        assert_eq!(count.load(Ordering::Acquire), 2);
        assert_picture(&wire);
    }
    if repeat.is_some() {
        assert!(original.is_some());
        assert_eq!(after, original);
    }
    wire
}

fn picture() -> Vec<u8> {
    let mut data = vec![0x55; 1948];
    data[..6].copy_from_slice(&[0, 0, 0, 1, 0x65, 0x80]);
    data
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_stop_finishes_the_video_pes_flushed_by_mux_eos() {
    stopped(None, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeat_during_retirement_preserves_picture_and_original_deadline() {
    for cause in ["operator", "client"] {
        stop_with_repeat(None, None, Some(cause)).await;
    }
}

fn assert_picture(wire: &Wire) {
    let bytes = wire.bytes.lock();
    assert_eq!(bytes.len() % 188, 0);
    let mut pes = Vec::new();
    for ts in bytes[376..].as_chunks::<188>().0 {
        if ts[1] & 31 == 31 && ts[2] == 255 {
            continue;
        }
        assert_eq!((ts[0], ts[1] & 31, ts[2]), (0x47, 0, 65));
        let offset = if ts[3] & 32 == 0 {
            4
        } else {
            5 + usize::from(ts[4])
        };
        pes.extend_from_slice(&ts[offset..]);
    }
    let declared = 6 + usize::from(u16::from_be_bytes([pes[4], pes[5]]));
    assert_eq!(declared, 1962);
    assert_eq!(
        pes.len(),
        declared,
        "incomplete video PES after {GROUP}-byte offer"
    );
    assert_eq!(pes[9 + usize::from(pes[8])..], picture());
}

fn mixed() -> Vec<u8> {
    let mut bytes = Vec::new();
    for cc in 0..13 {
        let mut ts = [0x55; 188];
        ts[..4].copy_from_slice(&[0x47, 0, 68, 0x10 | cc]);
        if cc == 0 || cc == 9 {
            ts[1] = 0x40;
            ts[4..13].copy_from_slice(&[0, 0, 1, 0xe0, 0, 0, 0x80, 0, 0]);
        }
        if cc == 7 {
            let mut audio = [0xaa; 188];
            audio[..10].copy_from_slice(&[0x47, 0x40, 66, 0x10, 0, 0, 1, 0xc0, 0, 178]);
            bytes.extend(audio);
        }
        bytes.extend(ts);
    }
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reduced_payload_finishes_only_started_video_across_audio_and_next_start() {
    let bytes = mixed();
    let wire = stopped(Some(bytes.clone()), None).await;
    let expected = [&bytes[..GROUP], &bytes[8 * 188..10 * 188]].concat();
    assert_eq!(*wire.bytes.lock(), expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_or_dead_link_abandons_the_suffix_without_retry() {
    for error in [TransportError::SendBufferFull, TransportError::NotConnected] {
        let bytes = mixed();
        let wire = stopped(Some(bytes.clone()), Some(error)).await;
        assert_eq!(wire.attempts.load(Ordering::Relaxed), 1);
        assert_eq!(*wire.bytes.lock(), bytes[..6 * 188]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_video_start_gap_or_complete_picture_all_forbid_another_offer() {
    let mut no_start = mixed();
    no_start[1] = 0;
    let mut gap = mixed();
    gap[6 * 188 + 3] = 0x18;
    let mut complete = mixed();
    complete[8..10].copy_from_slice(&(6 * 184u16 - 6).to_be_bytes());
    for bytes in [no_start, gap, complete] {
        let wire = stopped(Some(bytes.clone()), None).await;
        assert_eq!(*wire.bytes.lock(), bytes[..6 * 188]);
    }
}
