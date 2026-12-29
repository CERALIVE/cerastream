//! The compensating element alone: rate updates, restarts, drains and tone quality.

use super::{alsa_drift, encode};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_check::Harness;
use parking_lot::Mutex;
use std::sync::Arc;

const PROGRAM: i32 = 48_000;
const PERIOD: f64 = 480.0;

type Frame = [f32; 2];

fn caps(rate: i32) -> gst::Caps {
    format!("audio/x-raw,format=F32LE,layout=interleaved,rate={rate},channels=2")
        .parse()
        .unwrap()
}

/// A rotating tone: its angle gives the source position of every sample.
fn tone(start: u32, count: u32, period: f64) -> Vec<Frame> {
    (start..start + count)
        .map(|frame| {
            let (sine, cosine) = (std::f64::consts::TAU * f64::from(frame) / period).sin_cos();
            [cosine as f32 / 2.0, sine as f32 / 2.0]
        })
        .collect()
}

fn buffer(frames: &[Frame], flags: gst::BufferFlags) -> gst::Buffer {
    let bytes = frames
        .iter()
        .flat_map(|[left, right]| [left.to_le_bytes(), right.to_le_bytes()])
        .flatten()
        .collect::<Vec<_>>();
    let mut buffer = gst::Buffer::with_size(bytes.len()).unwrap();
    let data = buffer.get_mut().unwrap();
    data.copy_from_slice(0, &bytes).unwrap();
    data.set_flags(flags);
    buffer
}

struct Rig {
    harness: Harness,
}

impl Rig {
    fn new(element: &gst::Element, rate: i32) -> Self {
        let mut harness = Harness::with_element(element, Some("sink"), Some("src"));
        harness.set_caps(caps(PROGRAM), caps(PROGRAM));
        let mut rig = Self { harness };
        rig.set_rate(rate);
        rig
    }

    fn adapter(rate: i32) -> Self {
        gst::init().unwrap();
        Self::new(&alsa_drift::compensator().unwrap(), rate)
    }

    fn send(&mut self, event: gst::Event) {
        assert!(self.harness.push_event(event));
    }

    /// CAPS alone. The harness helper would also send a new segment.
    fn set_rate(&mut self, rate: i32) {
        self.send(gst::event::Caps::new(&caps(rate)));
    }

    fn new_segment(&mut self) {
        let segment = gst::FormattedSegment::<gst::ClockTime>::new();
        self.send(gst::event::Segment::new(&segment));
    }

    fn push(&mut self, frames: &[Frame], flags: gst::BufferFlags) -> Vec<Frame> {
        self.harness.push(buffer(frames, flags)).unwrap();
        self.output()
    }

    fn finish(&mut self) -> Vec<Frame> {
        self.send(gst::event::Eos::new());
        self.output()
    }

    fn output(&mut self) -> Vec<Frame> {
        let mut frames = Vec::new();
        while let Some(buffer) = self.harness.try_pull() {
            let map = buffer.map_readable().unwrap();
            let (samples, rest) = map.as_slice().as_chunks::<4>();
            assert!(rest.is_empty());
            frames.extend(
                samples
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|frame| frame.map(f32::from_le_bytes)),
            );
        }
        frames
    }
}

/// Source position of every sample, read back from the tone itself.
fn positions(output: &[Frame]) -> Vec<f64> {
    let mut last = 0f64;
    output
        .iter()
        .map(|[x, y]| {
            let angle = f64::from(*y).atan2(f64::from(*x)) * PERIOD / std::f64::consts::TAU;
            let step = angle - last;
            last += step - (step / PERIOD).round() * PERIOD;
            last
        })
        .collect()
}

#[test]
fn repeated_unity_crossings_do_not_accumulate_loss() {
    for changes in [20, 200, 2_000] {
        let mut rig = Rig::adapter(PROGRAM);
        let mut output = Vec::new();
        let mut progress = Vec::new();
        let (mut fed, mut expected) = (0u32, 0f64);
        for rate in [
            48_000, 48_001, 48_000, 47_999, 48_000, 48_096, 48_000, 47_904,
        ]
        .into_iter()
        .cycle()
        .take(changes)
        {
            rig.set_rate(rate);
            for count in [480, 441, 7] {
                output.extend(rig.push(&tone(fed, count, PERIOD), gst::BufferFlags::empty()));
                fed += count;
                expected += f64::from(count) * f64::from(PROGRAM) / f64::from(rate);
            }
            progress.push((fed, output.len()));
        }
        output.extend(rig.finish());
        let residual = expected - output.len() as f64;
        let position = positions(&output);
        let lag = |(fed, delivered): &(u32, usize)| f64::from(fed - 1) - position[delivered - 1];
        let (least, most) = progress
            .iter()
            .map(lag)
            .fold((f64::MAX, f64::MIN), |(least, most), lag| {
                (least.min(lag), most.max(lag))
            });
        let end = lag(&(fed, output.len()));
        let step = position[64..output.len() - 64]
            .windows(2)
            .fold(0f64, |worst, pair| {
                worst.max((pair[1] - pair[0] - 1.0).abs())
            });
        println!("changes={changes} lag={least:.4}..{most:.4} end={end:.4} residual={residual:.5} step={step:.5}");
        // The filter holds 32 frames and delays the tone by another 1/8, like stock
        // `audioresample`. The rest is rounding within one output interval.
        assert!(least > 32.1 && most < 33.15, "{changes} changes moved PCM");
        assert!(end.abs() < 1.05, "{changes} changes left PCM {end} behind");
        assert!(residual.abs() < 1.05, "{changes} changes lost {residual}");
        assert!(step < 0.02, "{changes} changes stepped by {step}");
    }
}

#[test]
fn short_buffers_drain_once_before_eos() {
    // The first output needs 33 frames, so several of these start with none.
    for sizes in [&[480, 7][..], &[5], &[33], &[1; 40], &[10, 0, 470], &[0]] {
        let total = sizes.iter().sum::<u32>();
        let mut whole = Rig::adapter(PROGRAM);
        let mut expected = whole.push(&tone(0, total, PERIOD), gst::BufferFlags::DISCONT);
        expected.extend(whole.finish());
        assert_eq!(expected.len(), usize::try_from(total).unwrap());

        let mut rig = Rig::adapter(PROGRAM);
        let order = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&order);
        rig.harness
            .element()
            .unwrap()
            .static_pad("src")
            .unwrap()
            .add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
                move |_, info| {
                    if info.buffer().is_some() {
                        seen.lock().push("buffer");
                    } else if info
                        .event()
                        .is_some_and(|e| e.type_() == gst::EventType::Eos)
                    {
                        seen.lock().push("eos");
                    }
                    gst::PadProbeReturn::Ok
                },
            );
        let mut output = Vec::new();
        let mut fed = 0;
        for count in sizes {
            let flags = if fed == 0 {
                gst::BufferFlags::DISCONT
            } else {
                gst::BufferFlags::empty()
            };
            output.extend(rig.push(&tone(fed, *count, PERIOD), flags));
            fed += count;
        }
        order.lock().clear();
        output.extend(rig.finish());
        assert!(output == expected, "{sizes:?} changed the samples");
        let tail: &[&str] = if total == 0 {
            &["eos"]
        } else {
            &["buffer", "eos"]
        };
        assert_eq!(*order.lock(), tail, "{sizes:?}");
    }
}

#[test]
fn only_a_real_break_forgets_the_waveform() {
    let after = tone(5_000, 960, PERIOD);
    let mut fresh = Rig::adapter(48_003);
    let mut expected = fresh.push(&after, gst::BufferFlags::empty());
    expected.extend(fresh.finish());

    let started = || {
        let mut rig = Rig::adapter(48_003);
        rig.push(&tone(0, 1_007, PERIOD), gst::BufferFlags::empty());
        rig
    };
    let flush = |rig: &mut Rig| {
        rig.send(gst::event::FlushStart::new());
        rig.send(gst::event::FlushStop::new(true));
    };

    let mut continued = started();
    continued.set_rate(48_002);
    continued.set_rate(48_003);
    let output = continued.push(&after, gst::BufferFlags::empty());
    assert_eq!(output.len(), 960, "a rate change must keep the history");

    let mut discont = started();
    let mut output = discont.push(&after, gst::BufferFlags::DISCONT);
    output.extend(discont.finish());
    let mut drained = started().finish();
    assert_eq!(drained.len(), 32, "the filter holds 32 frames");
    drained.extend_from_slice(&expected);
    assert!(
        output == drained,
        "DISCONT must deliver the old tail, then start fresh"
    );

    let mut marked = started();
    marked
        .harness
        .push(buffer(&after, gst::BufferFlags::DISCONT))
        .unwrap();
    let _tail = marked.harness.try_pull().expect("old filter tail");
    let first = marked.harness.try_pull().expect("first fresh buffer");
    assert!(first.flags().contains(gst::BufferFlags::DISCONT));

    let mut segment = started();
    let order = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&order);
    segment
        .harness
        .element()
        .unwrap()
        .static_pad("src")
        .unwrap()
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                if info.buffer().is_some() {
                    seen.lock().push("buffer");
                } else if info
                    .event()
                    .is_some_and(|e| e.type_() == gst::EventType::Segment)
                {
                    seen.lock().push("segment");
                }
                gst::PadProbeReturn::Ok
            },
        );
    segment.new_segment();
    assert_eq!(*order.lock(), ["buffer", "segment"]);
    assert_eq!(segment.output(), started().finish());
    let mut output = segment.push(&after, gst::BufferFlags::empty());
    output.extend(segment.finish());
    assert!(output == expected, "segment kept old samples");

    let mut flushed = started();
    flush(&mut flushed);
    flushed.new_segment();
    let mut output = flushed.push(&after, gst::BufferFlags::empty());
    output.extend(flushed.finish());
    assert!(output == expected, "flush kept old samples");

    let mut ended = started();
    flush(&mut ended);
    assert!(ended.finish().is_empty(), "EOS replayed flushed samples");

    let mut stopped = started();
    let element = stopped.harness.element().unwrap();
    element.set_state(gst::State::Null).unwrap();
    element.set_state(gst::State::Playing).unwrap();
    stopped.send(gst::event::StreamStart::new("again"));
    stopped.set_rate(48_003);
    stopped.new_segment();
    let mut output = stopped.push(&after, gst::BufferFlags::empty());
    output.extend(stopped.finish());
    assert!(output == expected, "stop kept old samples");
}

#[test]
fn a_rebuilt_adapter_shares_nothing_with_the_old_one() {
    let (first, second) = (tone(0, 1_007, PERIOD), tone(1_007, 960, PERIOD));
    let run = |between: &mut dyn FnMut()| {
        let mut rig = Rig::adapter(47_998);
        let mut output = rig.push(&first, gst::BufferFlags::empty());
        between();
        output.extend(rig.push(&second, gst::BufferFlags::empty()));
        output.extend(rig.finish());
        output
    };
    let alone = run(&mut || {});
    let mut rebuilt = Vec::new();
    let old = run(&mut || rebuilt = run(&mut || {}));
    assert!(old == alone, "the rebuilt adapter disturbed the old one");
    assert!(
        rebuilt == alone,
        "the rebuilt adapter inherited old samples"
    );
}

#[test]
fn latency_matches_the_samples_held_back() {
    let mut rig = Rig::adapter(PROGRAM);
    let output = rig.push(&tone(0, 4_800, PERIOD), gst::BufferFlags::empty());
    let held = 4_800 - u64::try_from(output.len()).unwrap();
    assert!(held > 0, "unity must not bypass the filter");
    for rate in [48_000, 48_096, 47_904] {
        rig.set_rate(rate);
        let expected = (held * 1_000_000_000).div_ceil(u64::try_from(rate).unwrap());
        assert_eq!(
            rig.harness.query_latency(),
            Some(gst::ClockTime::from_nseconds(expected))
        );
    }
}

/// Level of the expected tone and of everything else, in dB relative to the input.
fn spectrum(output: &[Frame], period: f64) -> (f64, f64) {
    let interior = &output[1_000..output.len() - 1_000];
    let (mut real, mut imaginary, mut power) = (0f64, 0f64, 0f64);
    for (index, [x, y]) in interior.iter().enumerate() {
        let (x, y) = (f64::from(*x), f64::from(*y));
        let (sine, cosine) = (std::f64::consts::TAU * index as f64 / period).sin_cos();
        real += x * cosine + y * sine;
        imaginary += y * cosine - x * sine;
        power += x * x + y * y;
    }
    let count = interior.len() as f64;
    let wanted = (real * real + imaginary * imaginary) / (count * count);
    let decibels = |power: f64| 10.0 * (power / 0.25).log10();
    (decibels(wanted), decibels(power / count - wanted))
}

#[test]
fn a_high_tone_matches_stock_audioresample() {
    // The largest correction moves the second tone past the output's 24 kHz limit.
    let rate = 48_096;
    for frequency in [20_000.0, 23_990.0] {
        let period = f64::from(PROGRAM) / frequency;
        let input = tone(0, 48_000, period);
        let measure = |mut rig: Rig| {
            rig.set_rate(rate);
            let output = rig.push(&input, gst::BufferFlags::empty());
            spectrum(&output, period * f64::from(PROGRAM) / f64::from(rate))
        };
        let (level, other) = measure(Rig::adapter(PROGRAM));
        let stock = Rig::new(&encode::make("audioresample").unwrap(), PROGRAM);
        let (stock_level, stock_other) = measure(stock);
        println!(
            "{frequency} Hz adapter={level:.4}/{other:.2} dB stock={stock_level:.4}/{stock_other:.2} dB"
        );
        assert!((level - stock_level).abs() < 0.01);
        assert!(other < stock_other + 0.5);
    }
}
