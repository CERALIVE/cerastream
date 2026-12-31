//! Timestamp-preserving audio hand-over. Opening and ownership stay in audio.

use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use cerastream_core::graph::properties::CheckedPropertyExt;
use cerastream_core::switching::DEFAULT_AUDIO_CAPS;
use cerastream_ipc::error::EngineError;
use gst::ClockTime as Time;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use super::encode::{link, make, property_error};

struct CaptureTiming {
    missing_cycle: bool,
    correct_stamps: bool,
}

impl CaptureTiming {
    fn new(version: &str, grouped: bool) -> Self {
        // The latency query doesn't identify async links or itemize the
        // cycle. Only assume the omission on the image's grouped 1.4.2
        // stack. Since 4dccddd56439 the report already includes it.
        Self {
            missing_cycle: grouped && version == "1.4.2",
            correct_stamps: false,
        }
    }

    fn for_source(source: &gst::Element) -> Option<Self> {
        let factory = source.factory()?;
        if factory.name() != "pipewiresrc" {
            return None;
        }
        let grouped = source
            .property::<Option<gst::Structure>>("stream-properties")
            .is_some_and(|s| s.get::<&str>("node.group") == Ok("pipewire.dummy"));
        Some(Self::new(&factory.plugin()?.version(), grouped))
    }

    fn delay(&self, reported: Time, quantum: Time) -> Time {
        if self.missing_cycle {
            reported.saturating_add(quantum)
        } else {
            reported.max(quantum)
        }
    }

    fn capture_pts(&mut self, pts: Time, now: Time, quantum: Time, delay: Time) -> Option<Time> {
        // GstBaseSrc can shift even a correct PipeWire stamp to delivery
        // time at startup. A late callback can hide that shift. Remember
        // the first impossible stamp for this capture open only.
        self.correct_stamps |= now.saturating_sub(pts) < quantum / 2;
        if self.correct_stamps {
            // Clamping would overlap and trim the next real packet.
            pts.checked_sub(delay)
        } else {
            Some(pts)
        }
    }

    fn apply(
        &mut self,
        source: &gst::Element,
        buffer: &mut gst::Buffer,
    ) -> Result<Option<Time>, gst::FlowError> {
        // pipewiresrc can omit duration. Normalized S16LE stereo carries
        // four bytes per frame at 48 kHz.
        let frames = u64::try_from(buffer.size() / 4).map_err(|_| gst::FlowError::Error)?;
        let quantum = Time::SECOND
            .mul_div_floor(frames, 48_000)
            .ok_or(gst::FlowError::Error)?;
        let mut query = gst::query::Latency::new();
        let reported = if source.query(&mut query) {
            query.result().1
        } else {
            Time::ZERO
        };
        let delay = self.delay(reported, quantum);
        if let (Some(pts), Some(now)) = (buffer.pts(), source.current_running_time()) {
            let Some(corrected) = self.capture_pts(pts, now, quantum, delay) else {
                return Ok(None);
            };
            if corrected != pts {
                let buffer = buffer.make_mut();
                buffer.set_pts(corrected);
                if buffer.dts().is_some() {
                    buffer.set_dts(corrected);
                }
            }
        }
        Ok(Some(delay))
    }
}

pub(super) fn attach_capture(
    pipeline: &gst::Pipeline,
    source: &gst::Element,
    input: &gst::Element,
) -> Result<(gst::Element, Arc<AtomicBool>), EngineError> {
    let input = input
        .clone()
        .dynamic_cast::<gst_app::AppSrc>()
        .map_err(|_| EngineError::Internal("audio bridge input is not appsrc".into()))?;
    #[cfg(test)]
    if let Some(delay) = tests::NEXT_CAPTURE_DELAY.take() {
        assert!(input.parent().is_none() && input.bus().is_none());
        input.set_latency(delay, Time::NONE);
    }
    pipeline.use_clock(Some(&gst::SystemClock::obtain()));
    // A synthetic source can bring the same private clock as its program.
    #[cfg(test)]
    if let Some(clock) = source.clock() {
        pipeline.use_clock(Some(&clock));
    }
    pipeline.set_start_time(gst::ClockTime::NONE);
    pipeline.set_base_time(
        input
            .base_time()
            .ok_or_else(|| EngineError::Internal("audio receiver has no base time".into()))?,
    );
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let capsfilter = make("capsfilter")?;
    let caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS)
        .map_err(|e| EngineError::Internal(format!("audio caps '{DEFAULT_AUDIO_CAPS}': {e}")))?;
    capsfilter
        .set_property_checked("caps", &caps)
        .map_err(property_error)?;
    let sink = gst_app::AppSink::builder()
        .sync(false)
        .async_(false)
        .max_buffers(2)
        .drop(true)
        .build();
    let weak_input = input.downgrade();
    let ready = Arc::new(AtomicBool::new(false));
    let delivered = Arc::clone(&ready);
    let mut timing = CaptureTiming::for_source(source);
    let weak_source = source.downgrade();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let Some(input) = weak_input.upgrade() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let mut buffer = sample.buffer_owned().ok_or(gst::FlowError::Error)?;
                if let (Some(timing), Some(source)) = (&mut timing, weak_source.upgrade()) {
                    let Some(delay) = timing.apply(&source, &mut buffer)? else {
                        return Ok(gst::FlowSuccess::Ok);
                    };
                    // Both switch pads run against the larger upstream latency.
                    if input.latency().0 != Some(delay) {
                        input.set_latency(delay, Time::NONE);
                    }
                }
                match input.push_buffer(buffer) {
                    Ok(success) => {
                        // The first usable packet and its latency must both
                        // be visible before the opener starts the program.
                        delivered.store(true, Ordering::Release);
                        Ok(success)
                    }
                    Err(gst::FlowError::Flushing) => Ok(gst::FlowSuccess::Ok),
                    Err(error) => Err(error),
                }
            })
            .build(),
    );
    pipeline
        .add_many([source, &convert, &resample, &capsfilter, sink.upcast_ref()])
        .map_err(|e| EngineError::Internal(format!("add PipeWire capture bridge: {e}")))?;
    link(source, &convert)?;
    link(&convert, &resample)?;
    link(&resample, &capsfilter)?;
    link(&capsfilter, sink.upcast_ref())?;
    Ok((sink.upcast(), ready))
}

/// Fix a program's clock and base time, once, while it is built: every capture's samples
/// are stamped on them, and a later change would move a running program's time.
pub(super) fn fix_clock(pipeline: &gst::Pipeline) {
    let clock = gst::SystemClock::obtain();
    pipeline.use_clock(Some(&clock));
    pipeline.set_start_time(gst::ClockTime::NONE);
    pipeline.set_base_time(clock.time());
}

/// The program end of a bridge, for a `program` (or a bin in it) whose clock is fixed.
pub(super) fn program_source(
    program: &impl IsA<gst::Element>,
    name: &str,
) -> Result<gst::Element, EngineError> {
    if program.start_time().is_some() {
        return Err(EngineError::Internal(
            "audio program clock is not fixed".into(),
        ));
    }
    let caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS)
        .map_err(|e| EngineError::Internal(format!("audio caps '{DEFAULT_AUDIO_CAPS}': {e}")))?;
    let source = gst_app::AppSrc::builder()
        .name(name)
        .is_live(true)
        .format(gst::Format::Time)
        .caps(&caps)
        .block(false)
        .max_bytes(0)
        .max_time(gst::ClockTime::from_mseconds(100))
        .leaky_type(gst_app::AppLeakyType::Downstream)
        .build();
    source.set_base_time(
        program
            .base_time()
            .ok_or_else(|| EngineError::Internal("audio program has no base time".into()))?,
    );
    let weak_source = source.downgrade();
    source
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("audio appsrc has no src pad".into()))?
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let age = weak_source.upgrade().and_then(|source| {
                let now = source.current_running_time()?;
                let pts = info.buffer()?.pts()?;
                let capture = source.latency().0.unwrap_or_default();
                Some(now.saturating_sub(pts).saturating_sub(capture))
            });
            // Bound sample age even after a delayed start or downstream backpressure.
            if age.is_none_or(|age| age > gst::ClockTime::from_mseconds(20)) {
                gst::PadProbeReturn::Drop
            } else {
                gst::PadProbeReturn::Ok
            }
        });
    Ok(source.upcast())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    thread_local! {
        // A tone used in place of pipewiresrc has no native latency report.
        pub(crate) static NEXT_CAPTURE_DELAY: std::cell::Cell<Option<Time>> = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn pipewire_capture_accounts_for_the_async_cycle_once() {
        for_each_capture(|_, _, _| {});
    }

    #[test]
    fn pre_zero_capture_cannot_consume_the_next_packet() {
        let mut timing = CaptureTiming::new("1.4.2", true);
        let quantum = Time::from_nseconds(21_333_333);
        let delay = Time::from_mseconds(48);
        let mut stamp =
            |pts| timing.capture_pts(pts, pts + Time::from_useconds(100), quantum, delay);
        assert_eq!(stamp(Time::from_nseconds(36_901_236)), None);
        assert_eq!(
            stamp(Time::from_nseconds(58_234_569)),
            Some(Time::from_nseconds(10_234_569))
        );
        assert_eq!(stamp(delay), Some(Time::ZERO));
    }

    #[test]
    fn late_callback_does_not_change_the_capture_clock_until_reopen() {
        let quantum = Time::from_nseconds(21_333_333);
        let delay = Time::from_mseconds(48);
        let first = Time::SECOND;
        for (version, grouped) in [("1.4.2", true), ("1.6.12", true), ("1.4.2", false)] {
            let mut timing = CaptureTiming::new(version, grouped);
            for (i, age) in [100, 15_000, 100].into_iter().enumerate() {
                let pts = first + quantum * i as u64;
                assert_eq!(
                    timing.capture_pts(pts, pts + Time::from_useconds(age), quantum, delay),
                    Some(pts - delay)
                );
            }
            let mut reopened = CaptureTiming::new(version, grouped);
            assert_eq!(
                reopened.capture_pts(first, first + delay, quantum, delay),
                Some(first)
            );
        }
    }

    pub(crate) fn for_each_capture(mut observe: impl FnMut(&str, bool, Time)) {
        let quantum = Time::from_nseconds(21_333_333);
        let device = Time::from_nseconds(26_666_666);
        let full = Time::from_nseconds(47_999_999);
        let now = Time::SECOND;
        let fresh = now - Time::from_useconds(100);
        let correct = now - Time::from_mseconds(49);
        for (version, grouped, reported, pts, expected, latency) in [
            ("1.4.2", true, device, fresh, fresh - full, full),
            ("1.6.12", true, full, fresh, fresh - full, full),
            ("fixed", true, full, correct, correct, full),
            ("1.4.2", false, device, fresh, fresh - device, device),
        ] {
            let mut timing = CaptureTiming::new(version, grouped);
            let delay = timing.delay(reported, quantum);
            assert_eq!(delay, latency, "{version}, grouped={grouped}");
            let corrected = timing.capture_pts(pts, now, quantum, delay).unwrap();
            assert_eq!(corrected, expected, "{version}, grouped={grouped}");
            let mut plausible = CaptureTiming::new(version, grouped);
            assert_eq!(
                plausible.capture_pts(correct, now, quantum, delay),
                Some(correct)
            );
            observe(version, grouped, corrected);
        }
    }
}
