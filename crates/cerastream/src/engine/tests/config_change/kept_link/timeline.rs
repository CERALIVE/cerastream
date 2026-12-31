//! Read the raw single-program fixture before a player can repair its timestamps.
use super::*;

#[derive(Default)]
pub(super) struct Times {
    pub(super) video: Vec<u64>,
    pub(super) audio: Vec<u64>,
    pub(super) pcr: Vec<u64>,
}

pub(super) fn times(bytes: &[u8]) -> Times {
    let mut t = Times::default();
    let mut last = std::collections::BTreeMap::new();
    assert!(bytes.len().is_multiple_of(188));
    for p in bytes.as_chunks::<188>().0 {
        assert_eq!(p[0], 0x47);
        assert_eq!(p[1] & 0x80, 0);
        let pid = u16::from_be_bytes([p[1] & 31, p[2]]);
        if pid == 8191 {
            continue;
        }
        let payload = p[3] & 16 != 0;
        let cc = p[3] & 15;
        if let Some(old) = last.insert(pid, cc) {
            assert_eq!(cc, (old + u8::from(payload)) & 15, "PID {pid}");
        }
        let mut pos = 4;
        if p[3] & 32 != 0 {
            pos = 5 + usize::from(p[4]);
            if p[4] > 0 {
                assert_eq!(p[5] & 128, 0, "unexpected discontinuity");
                if p[5] & 16 != 0 {
                    assert!(p[4] >= 7);
                    // A receiver can take another clock track for another program.
                    assert_eq!(pid, 65, "clock carrier");
                    let base = (u64::from(u32::from_be_bytes(p[6..10].try_into().unwrap())) << 1)
                        | u64::from(p[10] >> 7);
                    let ext = u16::from_be_bytes([p[10] & 1, p[11]]);
                    assert!(ext < 300);
                    t.pcr.push(base * 300 + u64::from(ext));
                }
            }
        }
        if payload && p[1] & 64 != 0 && matches!(pid, 65 | 66) {
            let pes = &p[pos..];
            assert_eq!(&pes[..3], &[0, 0, 1]);
            assert_ne!(pes[7] & 128, 0);
            let stamp = &pes[9..14];
            let word = |i| u64::from(u16::from_be_bytes([stamp[i], stamp[i + 1]]) >> 1);
            let pts = (u64::from(stamp[0] & 14) << 29) | (word(1) << 15) | word(3);
            if pid == 65 {
                t.video.push(pts);
            } else {
                t.audio.push(pts);
            }
        }
    }
    t
}

impl Receiver {
    pub(in crate::engine) fn expect_tracks(&self, engine: &Engine) {
        self.expect_program(engine);
        let from = self.got.0.lock().bytes.len();
        assert!(self.wait(|got| {
            let t = times(&got.bytes[from..]);
            t.video.len() >= 8 && t.audio.len() >= 8 && t.pcr.len() >= 2
        }));
    }

    /// How much it has got by now.
    pub(in crate::engine) fn mark(&self) -> usize {
        self.got.0.lock().bytes.len()
    }

    /// It gets that many pictures after `mark`.
    pub(in crate::engine) fn expect_pictures(&self, mark: usize, count: usize) {
        assert!(self.wait(|got| times(&got.bytes[mark..]).video.len() >= count));
    }

    /// Since `mark` every picture and every sound packet came one step of that kind after the last, in
    /// ticks of the 90 kHz clock.
    pub(in crate::engine) fn expect_even_steps(&self, mark: usize, steps: [u64; 2]) {
        assert!(self.wait(|got| {
            let t = times(&got.bytes[mark..]);
            t.video.len() > 20 && t.audio.len() > 20
        }));
        let t = times(&self.got.0.lock().bytes[mark..]);
        for (values, step) in [t.video, t.audio].into_iter().zip(steps) {
            for pair in values.windows(2) {
                let took = pair[1] - pair[0];
                assert!(took.abs_diff(step) <= 1, "{took} ticks, not {step}");
            }
        }
    }

    /// The longest step between two pictures, in ticks of the 90 kHz clock.
    pub(in crate::engine) fn longest_picture(&self) -> u64 {
        let video = times(&self.got.0.lock().bytes).video;
        let steps = video.windows(2).map(|pair| pair[1] - pair[0]);
        steps.max().expect("two pictures")
    }

    pub(in crate::engine) fn check_timeline(&self) {
        let got = self.got.0.lock();
        let t = times(&got.bytes);
        for (name, values) in [("video", t.video), ("audio", t.audio), ("PCR", t.pcr)] {
            assert!(values.len() >= 2, "missing {name}");
            for pair in values.windows(2) {
                assert!(pair[1] > pair[0], "{name} reversed or tied: {pair:?}");
            }
        }
    }
}

// A short fixture never crosses the 33-bit timestamp wrap. Check every raw
// packet, including tables and PCR when the carrier changes between muxes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_resizes_keep_elapsed_time_and_stop_starts_a_new_epoch() {
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let mut params = start_params();
    params.resolution = Some("1280x720".into());
    params.framerate = Some(30.0);
    params.audio =
        Some(serde_json::from_value(serde_json::json!({"mode":"default", "codec":"aac"})).unwrap());
    let receiver = Receiver::listen();
    params.srt.port = receiver.port;
    engine.start(params.clone()).await.unwrap();
    let mut start = 0;
    for size in ["1920x1080", "1280x720"] {
        let tail = tap(&engine);
        assert!(receiver.wait(|got| {
            let t = times(&got.bytes[start..]);
            t.video.len() >= 76 && t.audio.len() >= 118
        }));
        engine.known_good_tick();
        let change = engine
            .change_config(ChangeConfigParams {
                resolution: Some(size.into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(change.phase, ConfigChangePhase::Applied, "{change:?}");
        receiver.expect_program(&engine);
        let got = receiver.got.0.lock();
        let tail = tail.lock();
        assert!(tail.len() > 40 * 1316);
        let cut =
            start + position(&got.bytes[start..], &tail).expect("whole retiring tail") + tail.len();
        let old = times(&got.bytes[start..cut]);
        for pts in [&old.video, &old.audio] {
            assert!(pts.last().unwrap() - pts[0] >= 180_000);
        }
        drop(got);
        drop(tail);
        assert!(receiver.wait(|got| {
            let t = times(&got.bytes[cut..]);
            !t.video.is_empty() && !t.audio.is_empty() && !t.pcr.is_empty()
        }));
        let new = times(&receiver.got.0.lock().bytes[cut..]);
        assert!(new.video[0] >= old.video.last().unwrap() + 2999);
        assert!(new.audio[0] >= old.audio.last().unwrap() + 1920);
        assert!(new.pcr[0] > *old.pcr.last().unwrap());
        start = cut;
    }
    assert!(receiver.wait(|got| {
        let t = times(&got.bytes[start..]);
        t.video.len() > 10 && t.audio.len() > 10
    }));
    engine.stop(None).await.unwrap();
    receiver.expect_closed();
    receiver.check_timeline();
    let fresh = Receiver::listen();
    params.srt.port = fresh.port;
    engine.start(params).await.unwrap();
    assert!(fresh.wait(|got| {
        let t = times(&got.bytes);
        t.video.len() > 5 && t.audio.len() > 5
    }));
    engine.stop(None).await.unwrap();
    fresh.expect_closed();
    fresh.check_timeline();
    let t = times(&fresh.got.0.lock().bytes);
    for pts in [t.video[0], t.audio[0]] {
        assert!((324_000_000..324_090_000).contains(&pts));
    }
}
