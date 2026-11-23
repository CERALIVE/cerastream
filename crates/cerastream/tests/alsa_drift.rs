//! Finite, accelerated four-hour clock-domain test; no wall-clock soak.

#[path = "../src/engine/alsa_drift.rs"]
mod alsa_drift;
#[path = "../src/engine/encode/elements.rs"]
mod encode;
#[path = "alsa_drift/native_source.rs"]
mod native_source;
#[path = "alsa_drift/source.rs"]
mod source;

use std::sync::{Arc, Mutex};

use gst::prelude::*;
use gstreamer as gst;
use source::{RATE, WRAP};

const SECONDS: u64 = 4 * 60 * 60;

#[derive(Default, Debug)]
struct Measurements {
    frames: u64,
    delivered_ns: u128,
    clock_ns: u64,
    previous: Option<(f64, f64)>,
    position: f64,
    discontinuities: u64,
    max_jump_ms: f64,
    max_offset_ms: f64,
    points: u64,
    sum_t: f64,
    sum_y: f64,
    sum_tt: f64,
    sum_ty: f64,
}

impl Measurements {
    fn observe(&mut self, buffer: &gst::BufferRef, ppm: i32, output_rate: u32) {
        let pts = buffer.pts().unwrap().nseconds() as f64 / 1e9;
        let map = buffer.map_readable().unwrap();
        self.delivered_ns += u128::from(u64::try_from(map.as_slice().len() / 8).unwrap())
            * 1_000_000_000
            / u128::from(output_rate);
        let frame_seconds = 1.0 / f64::from(output_rate);
        let capture_seconds = 1.0 / (f64::from(RATE) * (1.0 + f64::from(ppm) / 1e6));
        let phase_frames = f64::from(WRAP) / std::f64::consts::TAU;
        let mut last_offset = 0.0;
        for (index, bytes) in map.as_slice().as_chunks::<8>().0.iter().enumerate() {
            let left = f64::from(f32::from_le_bytes(bytes[..4].try_into().unwrap()));
            let right = f64::from(f32::from_le_bytes(bytes[4..].try_into().unwrap()));
            assert!(
                left.is_finite() && right.is_finite(),
                "non-finite delivered PCM"
            );
            if let Some((old_left, old_right)) = self.previous {
                let cross = old_left * right - old_right * left;
                let dot = old_left * left + old_right * right;
                // Small-angle error is <0.03 us per 100 ms at 8 kHz. Re-anchor
                // exactly every buffer; large jumps always use exact atan2.
                let angle = if dot > 0.0 && cross.abs() < 0.001 * dot {
                    cross / dot
                } else {
                    cross.atan2(dot)
                };
                let step = angle * phase_frames;
                let jump = (step * capture_seconds - frame_seconds).abs() * 1000.0;
                self.max_jump_ms = self.max_jump_ms.max(jump);
                if jump > 2.0 {
                    self.discontinuities += 1;
                }
                self.position += step;
            } else {
                self.position = right.atan2(left) * phase_frames;
            }
            self.previous = Some((left, right));
            self.frames += 1;
            let captured = self.position * capture_seconds;
            let presented = pts + index as f64 * frame_seconds;
            last_offset = (presented - captured) * 1000.0;
            self.max_offset_ms = self.max_offset_ms.max(last_offset.abs());
        }
        if let Some((left, right)) = self.previous {
            let principal = right.atan2(left) * phase_frames;
            let cycles = ((self.position - principal) / f64::from(WRAP)).round();
            self.position = principal + cycles * f64::from(WRAP);
        }
        self.points += 1;
        self.sum_t += pts;
        self.sum_y += last_offset;
        self.sum_tt += pts * pts;
        self.sum_ty += pts * last_offset;
    }

    fn slope(&self) -> f64 {
        let n = self.points as f64;
        3600.0 * (n * self.sum_ty - self.sum_t * self.sum_y)
            / (n * self.sum_tt - self.sum_t * self.sum_t)
    }
}

fn wait_for_capture_end(
    bus: &gst::Bus,
    clock: &gstreamer_check::TestClock,
    progress_window: gst::ClockTime,
) -> Option<gst::Message> {
    let mut last_progress = clock.time();
    loop {
        if let Some(message) = bus.timed_pop_filtered(
            progress_window,
            &[gst::MessageType::Eos, gst::MessageType::Error],
        ) {
            return Some(message);
        }
        let now = clock.time();
        if now <= last_progress {
            return None;
        }
        last_progress = now;
    }
}

fn characterize(ppm: i32, seconds: u64, driver_timestamps: bool) -> Measurements {
    gst::init().unwrap();
    let clock = gstreamer_check::TestClock::with_start_time(gst::ClockTime::ZERO);
    let pipeline = gst::Pipeline::new();
    pipeline.use_clock(Some(&clock));
    pipeline.set_start_time(gst::ClockTime::NONE);
    pipeline.set_base_time(gst::ClockTime::ZERO);
    let frequency = u64::try_from(1_000_000 + ppm).unwrap();
    let buffers = (seconds * 10 * frequency).div_ceil(1_000_000);
    let source = if std::env::var_os("CERASTREAM_ALSA_DRIFT_BASELINE").is_some() {
        let capture = native_source::source(ppm, &clock);
        capture.set_property("num-buffers", i32::try_from(buffers).unwrap());
        capture.upcast::<gst::Element>()
    } else {
        let capture = source::source(ppm, &clock);
        capture.set_property("num-buffers", i32::try_from(buffers).unwrap());
        if driver_timestamps {
            capture.static_pad("src").unwrap().add_probe(
                gst::PadProbeType::BUFFER,
                move |_, info| {
                    let buffer = info.buffer_mut().unwrap().make_mut();
                    let pts = buffer.pts().unwrap().nseconds();
                    let pts =
                        u64::try_from(u128::from(pts) * 1_000_000 / u128::from(frequency)).unwrap();
                    buffer.set_pts(gst::ClockTime::from_nseconds(pts));
                    gst::PadProbeReturn::Ok
                },
            );
        }
        alsa_drift::source(capture.upcast()).unwrap()
    };
    let sink = gstreamer_app::AppSink::builder()
        .sync(false)
        .async_(false)
        .build();
    let measurements = Arc::new(Mutex::new(Measurements::default()));
    let observed = Arc::clone(&measurements);
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let rate = sample
                    .caps()
                    .unwrap()
                    .structure(0)
                    .unwrap()
                    .get::<i32>("rate")
                    .unwrap();
                observed.lock().unwrap().observe(
                    sample.buffer().unwrap(),
                    ppm,
                    u32::try_from(rate).unwrap(),
                );
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    pipeline.add_many([&source, sink.upcast_ref()]).unwrap();
    source.link(&sink).unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    // Wait for EOS, not just the clock horizon: the resamplers still have to drain.
    let message = wait_for_capture_end(
        &pipeline.bus().unwrap(),
        &clock,
        gst::ClockTime::from_seconds(60),
    );
    pipeline.set_state(gst::State::Null).unwrap();
    let message = message.unwrap_or_else(|| {
        panic!(
            "accelerated capture stopped making progress: ppm={ppm} clock={} delivered_frames={}",
            clock.time(),
            measurements.lock().unwrap().frames
        )
    });
    assert!(
        matches!(message.view(), gst::MessageView::Eos(_)),
        "{message:?}"
    );
    let mut measurements = Arc::try_unwrap(measurements)
        .unwrap_or_else(|arc| Mutex::new(std::mem::take(&mut *arc.lock().unwrap())))
        .into_inner()
        .unwrap();
    measurements.clock_ns = clock.time().nseconds();
    assert!(
        measurements.clock_ns >= seconds * 1_000_000_000,
        "the independent clock must cover the full simulated horizon"
    );
    println!(
        "ALSA ppm={ppm} simulated_seconds={seconds} frames={} discontinuities={} max_jump_ms={:.6} max_offset_ms={:.6} slope_ms_per_hour={:.6} delivery_clock_delta_ms={:.6}",
        measurements.frames, measurements.discontinuities, measurements.max_jump_ms,
        measurements.max_offset_ms, measurements.slope(),
        measurements.delivered_ns.abs_diff(u128::from(measurements.clock_ns)) as f64 / 1e6
    );
    measurements
}

#[test]
fn four_hour_capture_stays_continuous_and_synchronized() {
    gst::init().unwrap();
    // A negative control stops after demonstrating the native discontinuity.
    let seconds = if std::env::var_os("CERASTREAM_ALSA_DRIFT_BASELINE").is_some() {
        10
    } else {
        SECONDS
    };
    let observations = std::thread::scope(|scope| {
        let cases = [100, -100, 550, -550]
            .map(|ppm| scope.spawn(move || (ppm, characterize(ppm, seconds, false))));
        cases.map(|case| case.join().unwrap())
    });
    let mut failures = Vec::new();
    for (ppm, m) in observations {
        assert!(m.frames > seconds * u64::from(RATE) * 99 / 100);
        if m.discontinuities != 0
            || m.max_offset_ms > 80.0
            || m.slope().abs() > 5.0
            || m.delivered_ns.abs_diff(u128::from(m.clock_ns)) > 80_000_000
        {
            failures.push(ppm);
        }
    }
    assert!(
        failures.is_empty(),
        "clock skews outside the fixed contract: {failures:?}"
    );
}

#[test]
fn capture_watchdog_rejects_a_stalled_synthetic_clock() {
    gst::init().unwrap();
    let clock = gstreamer_check::TestClock::with_start_time(gst::ClockTime::ZERO);
    let bus = gst::Bus::new();

    assert!(wait_for_capture_end(&bus, &clock, gst::ClockTime::ZERO).is_none());
}

#[test]
fn driver_timestamps_cannot_reset_capture_normalization() {
    let observations = characterize(550, 120, true);
    assert_eq!(observations.discontinuities, 0);
    assert!(observations.max_offset_ms <= 80.0);
}

#[test]
fn quadrature_sensor_detects_drops_and_repeats_across_phase_wrap() {
    gst::init().unwrap();
    let mut bytes = Vec::new();
    for frame in [
        WRAP - 2,
        WRAP - 1,
        WRAP,
        WRAP + 1,
        WRAP + 21,
        WRAP + 22,
        WRAP + 2,
        WRAP + 3,
    ] {
        let phase = std::f64::consts::TAU * f64::from(frame) / f64::from(WRAP);
        let (sine, cosine) = phase.sin_cos();
        bytes.extend_from_slice(&(cosine as f32).to_le_bytes());
        bytes.extend_from_slice(&(sine as f32).to_le_bytes());
    }
    let mut buffer = gst::Buffer::from_mut_slice(bytes);
    buffer.get_mut().unwrap().set_pts(gst::ClockTime::ZERO);
    let mut measurements = Measurements::default();
    measurements.observe(&buffer, 0, RATE);
    assert_eq!(measurements.frames, 8);
    assert_eq!(measurements.discontinuities, 2);
    assert!((measurements.position - 3.0).abs() < 0.001);
    assert!((measurements.max_jump_ms - 2.625).abs() < 0.001);
}
