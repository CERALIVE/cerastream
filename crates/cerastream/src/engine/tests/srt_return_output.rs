//! Judge the delivered program, not when the two switch callbacks ran.
use super::*;
use std::path::Path;

struct Capture(std::fs::File);

impl Transport for Capture {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }

    fn send(&self, bytes: &[u8]) -> Result<usize, TransportError> {
        (&self.0).write_all(bytes).unwrap();
        Ok(bytes.len())
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(TransportStats::default())
    }

    fn stop(&self) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_sound_never_blocks_video_and_can_join_later() {
    let mut gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    program.wait_for_sound(Sound::Tone, "initial");
    gateway.leave();
    program.wait_for(Picture::Black, "lost");
    program.wait_for_sound(Sound::Silence, "lost");
    program.wait_until("new reader", |s| !s.srt.as_ref().unwrap().is_rebuilding());
    let pad = program.in_session(|session| {
        session
            .pipeline
            .by_name("a_in_embedded_switch")
            .unwrap()
            .static_pad("sink_0")
            .unwrap()
    });
    // The track and segment arrive, but none of its buffers reach the switch.
    let (tx, dropped) = mpsc::sync_channel(1);
    let probe = pad
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let _ = tx.try_send(());
            gst::PadProbeReturn::Drop
        })
        .unwrap();
    assert!(gateway.publish(H264_WITH_SOUND));
    dropped.recv_timeout(BOUND).unwrap();
    program.wait_for(Picture::Publisher, "video without usable sound");
    program.hears_only(Sound::Silence, "sound stalled");
    pad.remove_probe(probe);
    program.wait_for_sound(Sound::Tone, "the same reader supplies sound later");
    assert_eq!(program.active().0, SRT_LEG);
    program.stop().await;
}

fn check_packet_times(path: &Path) {
    let packets = Command::new("ffprobe")
        .args(["-v", "error", "-show_packets", "-of", "json"])
        .arg(path)
        .output()
        .unwrap();
    assert!(packets.status.success());
    let data: serde_json::Value = serde_json::from_slice(&packets.stdout).unwrap();
    for kind in ["audio", "video"] {
        let mut last = None;
        for packet in data["packets"].as_array().unwrap() {
            if packet["codec_type"] == kind {
                let pts = packet["pts"].as_i64().unwrap();
                assert!(Some(pts) > last, "{kind}: {last:?} -> {pts}");
                last = Some(pts);
            }
        }
        assert!(last.is_some(), "missing {kind}");
    }
}

fn decoded_returns(path: &Path) -> Vec<f64> {
    let decoded = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-nostats",
            "-hide_banner",
            "-copyts",
            "-threads",
            "2",
            "-i",
        ])
        .arg(path)
        .args([
            "-vf",
            "signalstats,metadata=mode=print:key=lavfi.signalstats.YAVG:file=-",
            "-af",
            "silencedetect=n=-38dB:d=0.1",
            "-map",
            "0:v",
            "-map",
            "0:a",
            "-f",
            "null",
            "/dev/null",
        ])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&decoded.stderr);
    assert!(decoded.status.success(), "{log}");
    let mut white = Vec::new();
    let mut black = false;
    let mut pts = None;
    for line in String::from_utf8(decoded.stdout).unwrap().lines() {
        if let Some((_, value)) = line.split_once("pts_time:") {
            pts = Some(value.trim().parse::<f64>().unwrap());
        }
        if let Some(value) = line.strip_prefix("lavfi.signalstats.YAVG=") {
            let y = value.parse::<f64>().unwrap();
            if y == 16.0 {
                black = true;
            } else if y > 150.0 && black {
                white.push(pts.unwrap());
                black = false;
            }
        }
    }
    let tones: Vec<f64> = log
        .lines()
        .filter_map(|line| {
            let (_, end) = line.split_once("silence_end: ")?;
            let (time, duration) = end.split_once(" | silence_duration: ").unwrap();
            (duration.trim().parse::<f64>().unwrap() > 1.0).then(|| time.parse().unwrap())
        })
        .collect();
    eprintln!("decoded white={white:?} tone={tones:?}");
    assert_eq!(white.len(), 3, "{log}");
    assert_eq!(tones.len(), white.len(), "{log}");
    tones
        .iter()
        .zip(white)
        .map(|(a, v)| (a - v) * 1000.0)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn decoded_sound_and_picture_return_together() {
    let mut gateway = Gateway::publishing();
    let file = tempfile::NamedTempFile::new().unwrap();
    let transport = Arc::new(Capture(file.reopen().unwrap()));
    let program = Program::start_transport(gateway.port, params("srt"), None, transport)
        .await
        .unwrap();
    program.wait_for_sound(Sound::Tone, "initial");
    for phase in ["audio first", "video first", "together"] {
        for _ in 0..45 {
            assert_eq!(
                program.pictures.recv_timeout(BOUND).unwrap(),
                Picture::Publisher
            );
        }
        while program.sounds.try_recv().is_ok() {}
        gateway.leave();
        program.wait_for(Picture::Black, phase);
        program.wait_for_sound(Sound::Silence, phase);
        program.wait_until("fresh reader", |s| !s.srt.as_ref().unwrap().is_rebuilding());
        for _ in 0..60 {
            assert_eq!(
                program.pictures.recv_timeout(BOUND).unwrap(),
                Picture::Black
            );
        }
        let pad = program.in_session(|session| {
            session
                .pipeline
                .by_name("a_in_embedded_switch")
                .unwrap()
                .static_pad("sink_0")
                .unwrap()
        });
        let (tx, first) = mpsc::channel();
        let probe = pad
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                let _ = tx.send(());
                if phase == "video first" {
                    gst::PadProbeReturn::Drop
                } else {
                    gst::PadProbeReturn::Remove
                }
            })
            .unwrap();
        assert!(gateway.publish(Media {
            video_listed_late: phase == "audio first",
            ..H264_WITH_SOUND
        }));
        first.recv_timeout(BOUND).unwrap();
        if phase == "audio first" {
            program.forget_pictures();
            for _ in 0..90 {
                assert_eq!(
                    program.pictures.recv_timeout(BOUND).unwrap(),
                    Picture::Black
                );
            }
            gateway.tell(LIST_VIDEO);
        } else if phase == "video first" {
            let flow = program.in_session(|s| s.srt.as_ref().unwrap().flow());
            flow.wait_first(std::time::Instant::now() + BOUND, || Ok(()))
                .unwrap();
            program.forget_pictures();
            for _ in 0..6 {
                assert_eq!(
                    program.pictures.recv_timeout(BOUND).unwrap(),
                    Picture::Black
                );
            }
            pad.remove_probe(probe);
        }
        program.wait_for(Picture::Publisher, phase);
        program.wait_for_sound(Sound::Tone, phase);
    }
    for _ in 0..45 {
        assert_eq!(
            program.pictures.recv_timeout(BOUND).unwrap(),
            Picture::Publisher
        );
    }
    program.stop().await;
    let offsets = decoded_returns(file.path());
    eprintln!("sound minus picture (ms): {offsets:?}");
    assert!(offsets.iter().all(|ms| ms.abs() <= 40.0), "{offsets:?}");
    check_packet_times(file.path());
}
