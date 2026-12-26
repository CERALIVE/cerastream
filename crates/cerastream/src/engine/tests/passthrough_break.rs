//! A passthrough camera ignores the configured bitrate, so the catch-up ring must
//! hold the same seconds of it as of a stream encoded at that bitrate (ADR-0009 §6.1).

use super::*;
use crate::engine::catchup::{window_bytes, CatchUpRing, RING_ABSOLUTE_CAP_BYTES};
use crate::engine::egress_signals::resume_rewind_chunks;
use cerastream_transport::PAYLOAD_FULL;
use parking_lot::Mutex;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

/// A link that can be cut. It keeps what each connection took.
#[derive(Default)]
struct Link {
    cut: AtomicBool,
    taken: Mutex<Vec<Vec<u8>>>,
    progress: tokio::sync::Notify,
}

impl Transport for Link {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        self.taken.lock().push(Vec::new());
        self.cut.store(false, Ordering::Release);
        Ok(())
    }
    fn stop(&self) {}
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(TransportStats::default())
    }
    fn send(&self, bytes: &[u8]) -> Result<usize, TransportError> {
        if self.cut.load(Ordering::Acquire) {
            return Err(TransportError::Send(-1));
        }
        let mut taken = self.taken.lock();
        taken.last_mut().unwrap().extend_from_slice(bytes);
        self.progress.notify_one();
        Ok(bytes.len())
    }
}

impl Link {
    fn len(&self, connection: usize) -> usize {
        self.taken.lock().get(connection).map_or(0, Vec::len)
    }

    async fn takes(&self, connection: usize, bytes: usize) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while self.len(connection) < bytes {
                self.progress.notified().await;
            }
        })
        .await
        .expect("the stream stalled");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_connection_gets_all_a_fast_camera_sent() {
    if !in_own_process("passthrough_break::a_replaced_connection_gets_all_a_fast_camera_sent") {
        return;
    }
    let recording = recorded_camera::record_pattern(
        "video/x-raw,format=I420,width=640,height=360,framerate=30/1 ! \
         x264enc tune=zerolatency speed-preset=ultrafast key-int-max=5 bitrate=20000 \
         byte-stream=true ! h264parse config-interval=-1 ! \
         video/x-h264,stream-format=byte-stream,alignment=au",
        30,
        "snow",
    );
    let second: usize = recording.1.iter().map(|frame| frame.size()).sum();
    let fixture = Fixture::new();
    let mut engine = two_cameras(&fixture, "rear", 5, true);
    CAMERA.lock().as_mut().unwrap().recorded = Some(recording);
    let link = Arc::new(Link::default());
    fixture.set_transport(&mut engine, link.clone());
    let mut request = start_params(Some("rear"));
    // The widest window leaves a slow host seconds to spare for the one-second redial.
    request.srt.latency_ms = 8_000;
    request.bitrate.max_bitrate = 500;
    assert!(second as u64 > 3 * window_bytes(8_000, 500_000));
    engine.start(request).await.unwrap();
    assert_eq!(started(&engine).passthrough, Some(true));

    link.takes(0, second).await;
    link.cut.store(true, Ordering::Release);
    link.takes(1, link.len(0) + second * 3 / 2).await;
    engine.stop(None).await.unwrap();

    let taken = link.taken.lock();
    let [before, after] = taken.as_slice() else {
        panic!("{} connections", taken.len());
    };
    // Only the first repeated chunk differs: it carries the discontinuity mark.
    let repeated = &before[PAYLOAD_FULL..];
    assert!(
        [PAYLOAD_FULL, PAYLOAD_FULL + 188].map(|marked| after[marked..].starts_with(repeated))
            != [false; 2],
        "the new connection did not repeat what the dead one took"
    );
    let camera: Vec<u8> = after[PAYLOAD_FULL + 188..]
        .as_chunks::<188>()
        .0
        .iter()
        .filter(|packet| packet[2] == 65 && packet[3] & 16 != 0)
        .map(|packet| packet[3] & 15)
        .collect();
    let gaps = camera
        .windows(2)
        .filter(|w| w[1] != (w[0] + 1) & 15)
        .count();
    assert_eq!(gaps, 0, "pictures sent during the break are missing");
}

const PICTURE_MS: u64 = 40;

/// The chunks of one picture at `mbps`.
fn chunks(mbps: usize) -> usize {
    mbps * 1_000_000 / 8 * PICTURE_MS as usize / 1_000 / PAYLOAD_FULL
}

fn film(ring: &CatchUpRing, mbps: usize, span_ms: Range<u64>, sent: bool) {
    let mut chunk = vec![0; PAYLOAD_FULL];
    for now_ms in span_ms.step_by(PICTURE_MS as usize) {
        for _ in 0..chunks(mbps) {
            ring.push(&chunk, now_ms);
            if sent {
                let next = ring.next_unsent(&mut chunk, Duration::ZERO).unwrap();
                ring.commit_sent(next.seq);
            }
        }
    }
}

fn camera_ring(srt_latency_ms: u32) -> CatchUpRing {
    let ring = CatchUpRing::for_session(srt_latency_ms, 2_000_000);
    ring.follow_camera();
    ring
}

#[test]
fn the_ring_holds_the_whole_window_of_any_camera_up_to_the_cap() {
    for (mbps, window_ms) in [(1, 2_000), (20, 2_000), (100, 2_000), (20, 8_000)] {
        let ring = camera_ring(window_ms);
        film(&ring, mbps, 0..12_000, true);
        let pictures = u64::from(window_ms) / PICTURE_MS + 1;
        let expected = pictures as usize * chunks(mbps);
        assert_eq!(
            ring.stats().retained_chunks,
            expected,
            "{mbps} Mb/s, {window_ms} ms"
        );
    }
    let ring = camera_ring(8_000);
    film(&ring, 100, 0..12_000, true);
    let room = RING_ABSOLUTE_CAP_BYTES - ring.stats().bytes;
    assert!(room < PAYLOAD_FULL as u64, "{room} bytes under the cap");
}

#[test]
fn the_resume_margin_follows_the_rate_the_camera_sent() {
    for mbps in [1, 20, 100] {
        let ring = camera_ring(500);
        film(&ring, mbps, 0..5_000, true);
        ring.rewind(resume_rewind_chunks(
            0,
            500,
            ring.rewind_bitrate_bps(),
            PAYLOAD_FULL,
        ));
        let repeated = ring.stats().backlog_chunks as f64 / chunks(mbps) as f64;
        let latency = 500.0 / PICTURE_MS as f64;
        assert!(
            (latency - 1.0..=latency + 1.0).contains(&repeated),
            "{mbps} Mb/s repeats {repeated} pictures, not {latency}"
        );
    }
}

#[test]
fn repeated_media_that_ages_out_leaves_the_unsent_media_behind_it() {
    let ring = camera_ring(2_000);
    film(&ring, 20, 0..1_000, true);
    film(&ring, 20, 1_000..2_000, false);
    let unsent = ring.stats().backlog_chunks;
    ring.rewind(usize::MAX);

    let mut chunk = Vec::new();
    for (now_ms, pictures) in [(2_500, 12), (2_600, 10)] {
        assert!(!ring.skip_to_live(now_ms));
        assert_eq!(
            ring.stats().backlog_chunks,
            unsent + pictures * chunks(20),
            "at {now_ms} ms"
        );
        let next = ring.next_unsent(&mut chunk, Duration::ZERO).unwrap();
        assert!(next.discontinuous, "at {now_ms} ms");
        ring.commit_sent(next.seq);
    }

    // What was never sent goes the same way, until nothing is fresh.
    assert!(!ring.skip_to_live(3_000));
    assert_eq!(ring.stats().backlog_chunks, unsent);
    assert!(ring.skip_to_live(3_001));
    assert_eq!(ring.stats().dropped_unsent, chunks(20) as u64);
    assert!(!ring.skip_to_live(3_500));
    assert_eq!(ring.stats().skip_to_live, 1);
    assert!(ring.skip_to_live(3_961));
    assert_eq!(ring.stats().dropped_unsent, unsent as u64);
}
