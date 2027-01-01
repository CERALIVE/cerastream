use super::*;
use crate::engine::audio_delay_tests::harness::PipelineStop;
use crate::engine::config_change_tests::kept_link::Receiver;
use cerastream_transport::{SrtTransport, Transport, TransportConfig};
use gst::ClockTime as Time;
use std::process::Command;

// MPEG-TS uses a one-hour origin. Measure actual decoded impulses on either
// side of silence, not just the distance between compressed packets.
const ORIGIN: i64 = 3600 * 90_000;
const IMPULSES: [usize; 2] = [6, 36];

#[test]
fn aac_priming_alsa_recording_and_srt() {
    verify(AudioBackend::Alsa, 0, false);
}

#[test]
fn aac_priming_pipewire_recording_and_srt() {
    verify(AudioBackend::Pipewire, 200, false);
}

#[test]
fn aac_priming_signalled_by_the_encoder_is_not_applied_twice() {
    verify(AudioBackend::Pipewire, 200, true);
}

fn verify(backend: AudioBackend, start_ms: u64, signalled: bool) {
    gst::init().unwrap();
    let file = tempfile::NamedTempFile::new().unwrap();
    let pipeline = gst::Pipeline::new();
    let stop = PipelineStop(pipeline.clone());
    fix_clock(&pipeline);
    let mut branch = build_device_audio_source(
        &pipeline,
        "mic",
        &ResolvedAudioDevice::new(backend, "mic", "mic"),
        Arc::new(|_| panic!("feed the normalized device pad")),
        InitialAudio::Lost,
        "receiver",
    )
    .unwrap();
    // Feed the same normalized PCM to each backend, with no wall-clock races.
    for child in pipeline.children() {
        if child != branch.switch {
            child.set_locked_state(true);
        }
    }
    pipeline.use_clock(None::<&gst::Clock>);
    let mux = make("mpegtsmux").unwrap();
    mux.set_property("alignment", 7i32);
    let sink = make("filesink").unwrap();
    sink.set_property("location", file.path().to_str().unwrap());
    sink.set_property("sync", false);
    sink.set_property("async", false);
    pipeline.add_many([&mux, &sink]).unwrap();
    mux.link(&sink).unwrap();
    let (encoder, parser) = make_audio_encode_pair(&NetworkAudioBranch {
        encoder: "voaacenc",
        parser: "aacparse",
    })
    .unwrap();
    if signalled {
        // Model a codec which already dates its encoded frames earlier
        // and marks the leading padding on its first access unit.
        encoder
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, |_, info| {
                let b = info.buffer_mut().unwrap().make_mut();
                let pts = b.pts().unwrap();
                if pts == Time::from_mseconds(200) {
                    gstreamer_audio::AudioClippingMeta::add(
                        b,
                        1600.default_format(),
                        0.default_format(),
                    );
                }
                let adjusted = pts - Time::from_nseconds(33_333_333);
                b.set_pts(adjusted);
                b.set_dts(adjusted);
                gst::PadProbeReturn::Ok
            });
    }
    build_program_audio_tail(&pipeline, &mux, branch.output(), &encoder, &parser).unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    let caps = format!("{DEFAULT_AUDIO_CAPS},channel-mask=(bitmask)0x3")
        .parse::<gst::Caps>()
        .unwrap();
    for pad in [&branch.device_pad, &branch.silence_pad] {
        assert!(pad.send_event(gst::event::StreamStart::new(&pad.name())));
        assert!(pad.send_event(gst::event::Caps::new(&caps)));
        assert!(pad.send_event(gst::event::Segment::new(
            &gst::FormattedSegment::<Time>::new()
        )));
    }
    let stamp = |i: usize| {
        Time::from_mseconds(start_ms)
            + Time::from_nseconds(u64::try_from(i).unwrap() * 1_024_000_000_000 / 48_000)
    };
    for i in 0..48 {
        let quiet = (12..28).contains(&i);
        if matches!(i, 0 | 12 | 28) {
            branch
                .select(if quiet {
                    AudioLeg::Silence
                } else {
                    AudioLeg::Device
                })
                .unwrap();
        }
        let mut data = vec![0u8; 4096];
        if IMPULSES.contains(&i) {
            data[..4].copy_from_slice(&[0, 112, 0, 112]);
        }
        let mut b = gst::Buffer::from_mut_slice(data);
        let buf = b.get_mut().unwrap();
        buf.set_pts(stamp(i));
        buf.set_duration(stamp(i + 1) - stamp(i));
        let pad = if quiet {
            &branch.silence_pad
        } else {
            &branch.device_pad
        };
        pad.chain(b).unwrap();
    }
    assert!(branch
        .output()
        .static_pad("src")
        .unwrap()
        .push_event(gst::event::Eos::new()));
    let msg = pipeline
        .bus()
        .unwrap()
        .timed_pop_filtered(
            Time::from_seconds(5),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        )
        .unwrap();
    assert!(matches!(msg.view(), gst::MessageView::Eos(_)), "{msg:?}");
    drop(stop);
    let bytes = std::fs::read(file.path()).unwrap();
    assert!(!bytes.is_empty() && bytes.len().is_multiple_of(1316));
    let receiver = Receiver::listen();
    let sender = SrtTransport::srt_direct().unwrap();
    sender
        .start(&TransportConfig::loopback(receiver.port).with_latency_ms(200))
        .unwrap();
    for chunk in bytes.as_chunks::<1316>().0 {
        assert_eq!(sender.send(chunk).unwrap(), chunk.len());
    }
    receiver.expect_bytes(&bytes);
    sender.stop();
    receiver.expect_closed();
    check_decoded(file.path(), i64::try_from(start_ms).unwrap() * 90);
}

fn check_decoded(file: &std::path::Path, start: i64) {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-f",
            "mpegts",
            "-select_streams",
            "a:0",
            "-show_entries",
            "frame=pts",
            "-of",
            "json",
        ])
        .arg(file)
        .output()
        .unwrap();
    assert!(probe.status.success(), "{:?}", probe.stderr);
    let rows: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
    let pts: Vec<_> = rows["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|frame| frame["pts"].as_i64().unwrap() - ORIGIN)
        .collect();
    assert!(
        pts[0] >= 0 && pts.windows(2).all(|p| p[0] < p[1]),
        "{pts:?}"
    );
    let decoded = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-xerror", "-f", "mpegts", "-i"])
        .arg(file)
        .args([
            "-map", "0:a:0", "-ac", "1", "-ar", "48000", "-f", "s16le", "-",
        ])
        .output()
        .unwrap();
    assert!(decoded.status.success(), "{:?}", decoded.stderr);
    let samples = decoded.stdout.as_chunks::<2>().0;
    assert_eq!(samples.len(), pts.len() * 1024);
    for block in IMPULSES {
        let (index, peak) = samples
            .iter()
            .enumerate()
            .filter(|(i, _)| i.abs_diff(block * 1024) < 4096)
            .max_by_key(|(_, b)| i16::from_le_bytes(**b).unsigned_abs())
            .unwrap();
        assert!(i16::from_le_bytes(*peak).unsigned_abs() > 1000);
        let actual = pts[index / 1024] * 8 + i64::try_from(index % 1024).unwrap() * 15;
        let expected = (start + i64::try_from(block).unwrap() * 1920) * 8;
        eprintln!(
            "block={block} first_pts={} error_samples={}",
            pts[0],
            (actual - expected) / 15
        );
        assert!(
            actual.abs_diff(expected) <= 15,
            "decoded impulse is more than one sample off"
        );
    }
}
