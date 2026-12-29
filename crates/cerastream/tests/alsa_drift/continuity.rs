use super::{alsa_drift, encode, source, watchdog, Measurements, RATE, WRAP};
use gst::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;
use std::sync::Arc;

const PROGRAM: i32 = 48_000;

#[derive(Default)]
struct Trace {
    rates: Vec<i32>,
    expected_frames: f64,
    input_end: f64,
    output: Measurements,
    expected_phase: f64,
    max_excess: f64,
}

impl Trace {
    fn input(&mut self, pad: &gst::Pad, buffer: &gst::BufferRef) {
        let caps = pad.current_caps().unwrap();
        let rate = caps.structure(0).unwrap().get::<i32>("rate").unwrap();
        if self.rates.last() != Some(&rate) {
            println!(
                "before {rate}: residual={:.5}",
                self.expected_frames - self.output.frames as f64
            );
            self.rates.push(rate);
        }
        self.expected_frames += (buffer.size() / 8) as f64 * f64::from(PROGRAM) / f64::from(rate);

        let map = buffer.map_readable().unwrap();
        let last = map.as_slice().as_chunks::<8>().0.last().unwrap();
        let x = f64::from(f32::from_le_bytes(last[..4].try_into().unwrap()));
        let y = f64::from(f32::from_le_bytes(last[4..].try_into().unwrap()));
        self.input_end = y.atan2(x) * f64::from(WRAP) / std::f64::consts::TAU;
    }

    fn output(&mut self, buffer: &gst::BufferRef) {
        let rate = *self.rates.last().unwrap();
        // Compare PCM in normalized frames, not elapsed device-clock time.
        self.output.observe(buffer, 0, PROGRAM.unsigned_abs());
        self.expected_phase += (buffer.size() / 8) as f64 * f64::from(rate) / f64::from(PROGRAM);
        let excess = self.output.position * f64::from(PROGRAM) / f64::from(RATE)
            - (self.expected_phase - 1.0);
        self.max_excess = self.max_excess.max(excess.abs());
    }

    fn continuous(&self) -> bool {
        let jump = self.output.max_jump_ms * f64::from(PROGRAM) / 1000.0;
        let cycles = (self.output.position - self.input_end) / f64::from(WRAP);
        let tail =
            (cycles - cycles.round()) * f64::from(WRAP) * f64::from(PROGRAM) / f64::from(RATE);
        let residual = self.expected_frames - self.output.frames as f64;
        println!(
            "rates={:?} jump={jump:.5} excess={:.5} tail={tail:.5} residual={residual:.5}",
            self.rates, self.max_excess
        );
        // Allow fractional resampling phase and finite-signal edge ringing,
        // not a missing filter tail at any change or at EOS.
        jump < 2.0 && self.max_excess < 6.0 && tail.abs() < 3.0 && residual.abs() < 3.0
    }
}

fn measure(ppm: i32, reverse: bool) -> Trace {
    let clock = gstreamer_check::TestClock::with_start_time(gst::ClockTime::ZERO);
    let pipeline = gst::Pipeline::new();
    pipeline.use_clock(Some(&clock));
    pipeline.set_start_time(gst::ClockTime::NONE);
    pipeline.set_base_time(gst::ClockTime::ZERO);
    let raw = source::source(ppm, &clock);
    raw.set_property("num-buffers", if reverse { 200i32 } else { 106i32 });
    if reverse {
        // Let the oscillator fall behind after five seconds. Only the
        // controller can decide when to return to 48 kHz.
        let program = gstreamer_check::TestClock::with_start_time(gst::ClockTime::ZERO);
        pipeline.use_clock(Some(&program));
        let capture = clock.clone();
        raw.static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                let ns = capture.time().nseconds();
                let extra = ns.saturating_sub(5_000_000_000) * 1100 / 1_000_000;
                program.set_time(gst::ClockTime::from_nseconds(ns + extra));
                gst::PadProbeReturn::Ok
            });
    }
    let graph = alsa_drift::source(raw.upcast()).unwrap();
    let setter = graph
        .downcast_ref::<gst::Bin>()
        .unwrap()
        .children()
        .into_iter()
        .find(|e| e.factory().unwrap().name() == "capssetter")
        .unwrap();
    let trace = Arc::new(Mutex::new(Trace::default()));
    let input = Arc::clone(&trace);
    setter.static_pad("src").unwrap().peer().unwrap().add_probe(
        gst::PadProbeType::BUFFER,
        move |pad, info| {
            input.lock().input(pad, info.buffer().unwrap());
            gst::PadProbeReturn::Ok
        },
    );
    let output = Arc::clone(&trace);
    graph
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            output.lock().output(info.buffer().unwrap());
            gst::PadProbeReturn::Ok
        });
    let sink = encode::make("fakesink").unwrap();
    sink.set_property("sync", false);
    sink.set_property("async", false);
    pipeline.add_many([&graph, &sink]).unwrap();
    graph.link(&sink).unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    let msg = watchdog::finish_capture(&pipeline, &clock, gst::ClockTime::from_seconds(5), ppm);
    assert!(matches!(msg.view(), gst::MessageView::Eos(_)), "{msg:?}");
    let result = std::mem::take(&mut *trace.lock());
    result
}

#[test]
fn detects_a_32_frame_gap() {
    gst::init().unwrap();
    let mut bytes = Vec::new();
    for i in [0, 1, 34, 35] {
        let (y, x) = (std::f64::consts::TAU * f64::from(i) / f64::from(PROGRAM)).sin_cos();
        bytes.extend_from_slice(&(x as f32).to_le_bytes());
        bytes.extend_from_slice(&(y as f32).to_le_bytes());
    }
    let mut buffer = gst::Buffer::from_mut_slice(bytes);
    buffer.get_mut().unwrap().set_pts(gst::ClockTime::ZERO);
    let mut trace = Trace::default();
    trace.rates.push(PROGRAM);
    trace.output(&buffer);
    assert!((trace.output.max_jump_ms * 48.0 - 32.0).abs() < 0.01);
    assert!((trace.max_excess - 32.0).abs() < 0.01);
}

#[test]
fn drifting_44100_timestamps_preserve_one_continuous_stream_and_tail() {
    gst::init().unwrap();
    // Hold compensation at unity to measure only the 44.1 to 48 kHz conversion.
    let clock = gstreamer_check::TestClock::with_start_time(gst::ClockTime::ZERO);
    let pipeline = gst::Pipeline::new();
    pipeline.use_clock(Some(&clock));
    let raw = gstreamer_app::AppSrc::builder()
        .is_live(true)
        .format(gst::Format::Time)
        .caps(
            &"audio/x-raw,format=F32LE,layout=interleaved,rate=44100,channels=2"
                .parse()
                .unwrap(),
        )
        .build();
    let graph = alsa_drift::source(raw.clone().upcast()).unwrap();
    let totals = Arc::new(Mutex::new((0usize, 0usize)));
    let seen = Arc::clone(&totals);
    graph
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let buffer = info.buffer().unwrap();
            let mut totals = seen.lock();
            if totals.0 > 0 && buffer.flags().contains(gst::BufferFlags::DISCONT) {
                totals.1 += 1;
            }
            totals.0 += buffer.size() / 8;
            gst::PadProbeReturn::Ok
        });
    let sink = encode::make("fakesink").unwrap();
    sink.set_property("sync", false);
    pipeline.add_many([&graph, &sink]).unwrap();
    graph.link(&sink).unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    let packet = gst::Buffer::from_slice(vec![0u8; 4410 * 8]);
    for i in 0..600 {
        let mut packet = packet.clone();
        let data = packet.make_mut();
        let time = gst::ClockTime::from_nseconds(i * 99_945_000);
        data.set_pts(time);
        data.set_dts(time);
        data.set_duration(gst::ClockTime::from_mseconds(100));
        data.set_offset(i * 4410);
        data.set_offset_end((i + 1) * 4410);
        raw.push_buffer(packet).unwrap();
    }
    raw.end_of_stream().unwrap();
    let msg = watchdog::finish_capture(&pipeline, &clock, gst::ClockTime::from_seconds(5), 550);
    assert!(matches!(msg.view(), gst::MessageView::Eos(_)), "{msg:?}");
    let (frames, breaks) = *totals.lock();
    assert_eq!(breaks, 0, "{frames} frames delivered");
    assert!(frames.abs_diff(60 * 48_000) <= 1, "{frames} frames");
}

#[test]
fn rate_changes_preserve_pcm_and_drain_at_eos() {
    gst::init().unwrap();
    let mut failed = Vec::new();
    for (ppm, reverse) in [(0, false), (550, false), (-550, false), (550, true)] {
        let trace = measure(ppm, reverse);
        let ok = trace.continuous();
        assert_eq!(trace.rates[0], PROGRAM);
        if ppm == 0 {
            assert_eq!(trace.rates.len(), 1);
        } else if reverse {
            assert!(trace
                .rates
                .windows(2)
                .any(|r| r[0] > PROGRAM && r[1] == PROGRAM));
        } else {
            assert!(trace.rates.len() >= 3);
            assert_eq!(
                (trace.rates.last().unwrap() - PROGRAM).signum(),
                ppm.signum()
            );
        }
        if !ok {
            failed.push((ppm, reverse));
        }
    }
    assert!(failed.is_empty(), "lost PCM: {failed:?}");
}
