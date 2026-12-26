use super::*;
use crate::engine::bitrate_bounds::MAX_BITRATE_CEILING_KBPS;
use crate::engine::catchup::window_bytes;
use cerastream_transport::PAYLOAD_FULL;
use parking_lot::{Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// How long the camera waits for a picture to be taken. What takes longer is a fault, not a
/// busy computer, and the camera then runs on.
const PATIENCE: Duration = Duration::from_secs(1);

static RECEIVER: Mutex<Option<Arc<Receiver>>> = Mutex::new(None);

#[derive(Default)]
struct Receiver {
    bytes: Mutex<Vec<u8>>,
    /// How many of them are the camera's, without what the stream wraps around them.
    pictures: AtomicUsize,
    arrived: Condvar,
    /// The stream is connected, and the camera has not run out of [`PATIENCE`].
    pacing: AtomicBool,
    sound: tokio::sync::Notify,
    first: tokio::sync::Notify,
}

impl Receiver {
    /// The muxer keeps the last bytes until they fill a payload.
    fn received(&self, size: usize) -> bool {
        self.pictures.load(Ordering::Relaxed) + PAYLOAD_FULL >= size
    }

    fn await_pictures(&self, size: usize) {
        let deadline = std::time::Instant::now() + PATIENCE;
        let mut bytes = self.bytes.lock();
        while self.pacing.load(Ordering::Relaxed) && !self.received(size) {
            if self.arrived.wait_until(&mut bytes, deadline).timed_out() {
                self.pacing.store(false, Ordering::Relaxed);
            }
        }
    }
}

/// Holds each picture of the stream until the receiver has the ones before it. At 100 Mb/s the
/// ring holds 50 ms, one and a half pictures, and a busy computer can keep the sender from
/// running for longer than that.
pub(super) fn pace(camera: &gst::GhostPad) {
    let Some(receiver) = RECEIVER.lock().clone() else {
        return;
    };
    let sent = AtomicUsize::new(0);
    camera
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let size = info.buffer().unwrap().size();
            receiver.await_pictures(sent.fetch_add(size, Ordering::Relaxed));
            gst::PadProbeReturn::Ok
        })
        .unwrap();
}

/// What this packet carries of a picture.
fn picture(packet: &[u8; 188]) -> &[u8] {
    if packet[2] != 65 || packet[3] & 16 == 0 {
        return &[];
    }
    let mut offset = if packet[3] & 32 == 0 {
        4
    } else {
        5 + usize::from(packet[4])
    };
    if packet[1] & 64 != 0 {
        offset += 9 + usize::from(packet[offset + 8]);
    }
    &packet[offset..]
}

impl Transport for Receiver {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        self.pacing.store(true, Ordering::Relaxed);
        Ok(())
    }
    fn stop(&self) {
        let _bytes = self.bytes.lock();
        self.pacing.store(false, Ordering::Relaxed);
        self.arrived.notify_all();
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(TransportStats::default())
    }
    fn send(&self, bytes: &[u8]) -> Result<usize, TransportError> {
        let mut received = self.bytes.lock();
        if received.is_empty() {
            self.first.notify_one();
        }
        received.extend_from_slice(bytes);
        let packets = bytes.as_chunks::<188>().0;
        let pictures = packets.iter().map(|packet| picture(packet).len()).sum();
        self.pictures.fetch_add(pictures, Ordering::Relaxed);
        self.arrived.notify_all();
        if packets.iter().any(|p| p[2] == 66) {
            self.sound.notify_one();
        }
        Ok(bytes.len())
    }
}

fn camera() -> Recording {
    recorded_camera::record_pattern(
        "video/x-raw,format=I420,width=640,height=360,framerate=30/1 ! \
         x264enc tune=zerolatency speed-preset=ultrafast key-int-max=5 bitrate=6000 vbv-buf-capacity=100 \
         byte-stream=true ! h264parse config-interval=-1 ! \
         video/x-h264,stream-format=byte-stream,alignment=au",
        30,
        "snow",
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_camera_outruns_the_configured_ring_before_audio() {
    if !in_own_process("delayed_pcr::passthrough_camera_outruns_the_configured_ring_before_audio") {
        return;
    }
    start(camera(), 2000).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fastest_camera_keeps_the_first_picture_at_maximum_delay() {
    if !in_own_process("delayed_pcr::fastest_camera_keeps_the_first_picture_at_maximum_delay") {
        return;
    }
    // Fill the same access units with H.264 filler data, not a CPU-bound
    // real-time encoder. At 30 fps this is 100 Mb/s before TS overhead.
    let mut recording = camera();
    let size = MAX_BITRATE_CEILING_KBPS as usize * 1000 / 8 / 30;
    for frame in &mut recording.1 {
        let mut data = frame.map_readable().unwrap().as_slice().to_vec();
        data.extend_from_slice(&[0, 0, 0, 1, 0x0c]);
        data.resize(size - 1, 0xff);
        data.push(0x80);
        let mut filled = gst::Buffer::from_mut_slice(data);
        filled.make_mut().set_flags(frame.flags());
        *frame = filled;
    }
    start(recording.clone(), 2000).await;
    start(recording, MAX_BITRATE_CEILING_KBPS).await;
}

async fn start(recording: Recording, ceiling: u32) {
    let fixture = Fixture::new();
    let mut engine = two_cameras(&fixture, "rear", 5, true);
    CAMERA.lock().as_mut().unwrap().recorded = Some(recording.clone());
    let receiver = Arc::new(Receiver::default());
    fixture.set_transport(&mut engine, receiver.clone());
    *RECEIVER.lock() = Some(receiver.clone());
    let mut request = start_params(Some("rear"));
    request.bitrate.max_bitrate = ceiling;
    request.audio = Some(
        serde_json::from_value(serde_json::json!({"mode":"default","codec":"aac","delay_ms":2000}))
            .unwrap(),
    );
    let bytes: usize = recording.1.iter().map(|frame| frame.size()).sum();
    let capacity = usize::try_from(window_bytes(200, u64::from(ceiling) * 1000)).unwrap();
    eprintln!("camera={bytes} B/s, ring={capacity} B");
    if ceiling == 2000 {
        assert_eq!(capacity, 625_000);
        assert!(bytes * 2 > capacity);
    }
    let start = std::time::Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(9), engine.start(request))
        .await
        .expect("Start stalled");
    result.expect("a delayed clock refused a healthy camera");
    tokio::time::timeout(Duration::from_secs(2), receiver.first.notified())
        .await
        .unwrap();
    eprintln!("Start and first send: {:?}", start.elapsed());
    assert!(!receiver
        .bytes
        .lock()
        .as_chunks::<188>()
        .0
        .iter()
        .any(|p| p[2] == 66));
    let encode = started(&engine);
    assert_eq!(encode.passthrough, Some(true));
    assert_eq!(encode.gop_probe_outcome.as_deref(), Some("eligible"));
    tokio::time::timeout(Duration::from_secs(6), receiver.sound.notified())
        .await
        .expect("the live sender never reached the delayed AAC packet");
    let stats = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .egress
        .ring
        .stats();
    assert_eq!(stats.dropped_unsent, 0);
    assert_eq!(stats.skip_to_live, 0);
    let paced = receiver.pacing.load(Ordering::Relaxed);
    assert!(paced, "a picture waited a second for the sender");
    engine.stop(None).await.unwrap();
    let sent = receiver.bytes.lock();
    if ceiling == 2000 {
        assert!(sent.len() > capacity);
    }
    let packets = sent.as_chunks::<188>().0;
    assert_eq!((packets[0][2], packets[1][2], packets[2][2]), (0, 32, 65));
    let pmt = &packets[1];
    assert!(pmt.windows(3).any(|w| w == [0x1b, 0xe0, 65]));
    assert!(pmt.windows(3).any(|w| w == [0x0f, 0xe0, 66]));
    let audio = packets.iter().position(|p| p[2] == 66).unwrap();
    assert!(audio * 188 > bytes, "AAC overtook the delayed pictures");
    if ceiling == 2000 {
        live_and_replay(&sent[..audio * 188]);
    }
    let mut frame = Vec::new();
    for packet in packets {
        if packet[2] == 65 && packet[1] & 64 != 0 && !frame.is_empty() {
            break;
        }
        frame.extend_from_slice(picture(packet));
    }
    let first = recording.1[0].map_readable().unwrap();
    let coded = first
        .windows(5)
        .position(|w| w == [0, 0, 0, 1, 0x0c])
        .unwrap_or(first.len());
    let fingerprint = &first[coded - 128..coded];
    assert!(
        frame.windows(128).any(|w| w == fingerprint),
        "lost first camera frame"
    );
}

// Replay the actual pre-AAC groups with deterministic producer and socket turns.
fn live_and_replay(prefix: &[u8]) {
    use crate::engine::{catchup::CatchUpRing, egress_signals::resume_rewind_chunks};
    let groups = prefix.as_chunks::<1316>().0;
    assert!(groups.len() > 1150, "only {} pre-AAC groups", groups.len());
    let group = |i: usize| &groups[i % groups.len()];
    let ring = CatchUpRing::for_session(200, 2_000_000);
    let take = |ring: &CatchUpRing, index: usize, marked: bool| {
        let mut bytes = Vec::new();
        let next = ring
            .next_unsent(&mut bytes, std::time::Duration::ZERO)
            .unwrap();
        assert_eq!((next.seq, next.discontinuous), (index as u64, marked));
        assert_eq!(bytes, group(index));
        ring.commit_sent(next.seq);
    };
    // Two sends available per arrival. The second slot stays empty because
    // the first 1,150 groups already went live instead of waiting for AAC.
    for i in 0..=1725 {
        ring.push(group(i), i as u64 * 1000 / 575);
        take(&ring, i, false);
        assert!(ring
            .next_unsent(&mut Vec::new(), std::time::Duration::ZERO)
            .is_none());
    }
    assert_eq!(ring.stats().dropped_unsent, 0);

    let ring = CatchUpRing::for_session(200, 2_000_000);
    for i in 0..140 {
        ring.push(group(i), i as u64 * 1000 / 575);
        if i < 40 {
            take(&ring, i, false);
        }
    }
    let rewind = resume_rewind_chunks(1, 200, 2_000_000, 1316);
    for _ in 0..2 {
        ring.rewind(rewind);
        for i in 2..40 {
            take(&ring, i, i == 2);
        }
    }
    take(&ring, 40, false);
}
