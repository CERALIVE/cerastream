use super::*;
use gst::ClockTime as Time;

#[test]
fn pipewire_switches_do_not_replay_pcm_or_reset_the_aac_clock() {
    gst::init().unwrap();
    super::super::audio_bridge::tests::for_each_capture(|version, grouped, origin| {
        // The measured Orange Pi phase, its reverse and two other alignments.
        for ns in [934_469, 10_000_000, 20_398_864, 5_333_333] {
            let case = format!("{version} grouped={grouped} overlap={ns}");
            replay(&case, origin, Time::from_nseconds(ns));
        }
    });
}

type Packet = (Time, Time, usize, u8);

fn switch_output(
    backend: AudioBackend,
    feed: impl FnOnce(&mut ProgramAudioBranch),
) -> (Vec<Packet>, Vec<u64>) {
    let pipeline = gst::Pipeline::new();
    fix_clock(&pipeline);
    let mut branch = build_device_audio_source(
        &pipeline,
        "mic",
        &ResolvedAudioDevice::new(backend, "mic", "mic"),
        Arc::new(|_| panic!("inject normalized PCM at the switch")),
        InitialAudio::Lost,
        "receiver",
    )
    .unwrap();
    let encoder = make("voaacenc").unwrap();
    let sink = gstreamer_app::AppSink::builder()
        .sync(false)
        .async_(false)
        .build();
    pipeline.add_many([&encoder, sink.upcast_ref()]).unwrap();
    gst::Element::link_many([branch.output(), &encoder, sink.upcast_ref()]).unwrap();
    let pcm = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&pcm);
    encoder
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let b = info.buffer().unwrap();
            observed.lock().push((
                b.pts().unwrap(),
                b.duration().unwrap(),
                b.size(),
                b.map_readable().unwrap().as_slice()[0],
            ));
            gst::PadProbeReturn::Ok
        });
    // Drive the real switch without a wall clock or live upstream tasks.
    for element in [sink.upcast_ref::<gst::Element>(), &encoder, &branch.switch] {
        element.set_state(gst::State::Playing).unwrap();
    }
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
    feed(&mut branch);
    let mut packets = Vec::new();
    while let Some(sample) = sink.try_pull_sample(Time::ZERO) {
        let pts = sample.buffer().unwrap().pts().unwrap();
        packets.push(pts.nseconds().mul_div_round(90_000, 1_000_000_000).unwrap());
    }
    for element in [&branch.switch, &encoder, sink.upcast_ref()] {
        element.set_state(gst::State::Null).unwrap();
    }
    let pcm = std::mem::take(&mut *pcm.lock());
    (pcm, packets)
}

fn replay(case: &str, origin: Time, overlap: Time) {
    let stamp = |n: u64| origin + Time::from_nseconds(n * 1_024_000_000_000 / 48_000);
    let (pcm, packets) = switch_output(AudioBackend::Pipewire, |branch| {
        for part in 0..5 {
            let silent = part % 2 == 1;
            branch
                .select(if silent {
                    AudioLeg::Silence
                } else {
                    AudioLeg::Device
                })
                .unwrap();
            let pad = if silent {
                &branch.silence_pad
            } else {
                &branch.device_pad
            };
            for n in part * 4..part * 4 + 4 {
                let index = n - part / 2;
                let mut b = gst::Buffer::from_mut_slice(vec![u8::from(!silent); 4096]);
                let buf = b.get_mut().unwrap();
                buf.set_pts(if silent {
                    stamp(index) - overlap
                } else {
                    stamp(index)
                });
                buf.set_duration(stamp(index + 1) - stamp(index));
                pad.chain(b).unwrap();
            }
        }
    });
    let mut end = stamp(0);
    let mut frames = 0;
    let mut legs = Vec::new();
    for &(pts, duration, size, marker) in pcm.iter() {
        assert_eq!(pts, end, "{case}: non-contiguous PCM, AAC {packets:?}");
        end = pts + duration;
        frames += size / 4;
        legs.push(marker);
    }
    legs.dedup();
    assert_eq!(legs, [1, 0, 1, 0, 1]);
    assert_eq!(frames, 18 * 1024, "{case}");
    assert_eq!(end, stamp(18), "{case}");
    let first = origin
        .nseconds()
        .mul_div_round(90_000, 1_000_000_000)
        .unwrap();
    assert_eq!(
        packets,
        (0..18).map(|n| first + n * 1920).collect::<Vec<_>>(),
        "{case}"
    );
}

#[test]
fn alsa_short_packets_join_the_independent_silence_clock() {
    gst::init().unwrap();
    // Orange Pi: 10 ms capture packets, with a short first packet and
    // occasional one-frame drift corrections. Silence runs at 1024 frames.
    let origin = Time::from_nseconds(15_071_584);
    let silence = |n: u64| Time::from_nseconds(1_035_696 + n * 1_024_000_000_000 / 48_000);
    let (pcm, aac) = switch_output(AudioBackend::Alsa, |branch| {
        let mut device = origin;
        for i in 0..1036 {
            let quiet = match i {
                416..=508 => Some(i - 416 + 196),
                911..=1004 => Some(i - 911 + 477),
                _ => None,
            };
            if matches!(i, 0 | 416 | 509 | 911 | 1005) {
                branch
                    .select(if quiet.is_some() {
                        AudioLeg::Silence
                    } else {
                        AudioLeg::Device
                    })
                    .unwrap();
            }
            let (pad, pts, duration, frames) = if let Some(n) = quiet {
                (
                    &branch.silence_pad,
                    silence(n),
                    silence(n + 1) - silence(n),
                    1024,
                )
            } else {
                match i {
                    509 => device = Time::from_nseconds(6_154_321_581),
                    1005 => device = Time::from_nseconds(12_164_196_577),
                    _ => {}
                }
                let frames = match i {
                    0 => 448,
                    304 | 404 | 599 | 699 | 799 | 899 => 479,
                    _ => 480,
                };
                let pts = device;
                let duration = Time::SECOND.mul_div_floor(frames, 48_000).unwrap();
                device += duration;
                (&branch.device_pad, pts, duration, frames)
            };
            let mut b = gst::Buffer::from_mut_slice(vec![
                u8::from(quiet.is_none());
                usize::try_from(frames).unwrap() * 4
            ]);
            let buf = b.get_mut().unwrap();
            buf.set_pts(pts);
            buf.set_duration(duration);
            if quiet.is_some() {
                buf.set_flags(gst::BufferFlags::GAP);
            }
            pad.chain(b).unwrap();
        }
    });
    let mut end = origin;
    let mut spans = Vec::new();
    let mut edges = Vec::new();
    for (pts, duration, size, marker) in pcm {
        if pts != end {
            edges.push(i128::from(pts.nseconds()) - i128::from(end.nseconds()));
        }
        end = pts + duration;
        if spans.last().is_none_or(|&(leg, _)| leg != marker) {
            spans.push((marker, 0));
        }
        spans.last_mut().unwrap().1 += size / 4;
    }
    assert!(edges.is_empty(), "PCM gaps and overlaps (ns): {edges:?}");
    assert_eq!(
        spans,
        [(1, 199646), (0, 95616), (1, 192378), (0, 96390), (1, 14008)]
    );
    assert_eq!(end, Time::from_nseconds(12_474_196_577));
    assert_eq!(aac.len(), 598_038 / 1024);
    assert!(aac.windows(2).all(|w| w[1] == w[0] + 1920));
}
