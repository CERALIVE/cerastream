//! ALSA capture follows the program clock across sustained skew and capture gaps.

#[path = "alsa_drift/capture_gap.rs"]
mod capture_gap;

use std::sync::Arc;

use cerastream_core::graph::properties::CheckedPropertyExt;
use cerastream_ipc::error::EngineError;
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use super::encode::{link, make, property_error};

struct Drift {
    first_delivery: Option<(gst::ClockTime, gst::ClockTime)>,
    next_pts: Option<gst::ClockTime>,
    delivered: gst::ClockTime,
    last_update: gst::ClockTime,
    filtered_phase: f32,
    rate: f32,
}

impl Default for Drift {
    fn default() -> Self {
        Self {
            first_delivery: None,
            next_pts: None,
            delivered: gst::ClockTime::ZERO,
            last_update: gst::ClockTime::ZERO,
            filtered_phase: 0.0,
            rate: 1.0,
        }
    }
}

impl Drift {
    fn update(
        &mut self,
        now: gst::ClockTime,
        duration: gst::ClockTime,
        gap: Option<gst::ClockTime>,
    ) -> (gst::ClockTime, Option<f32>) {
        let pts = self
            .next_pts
            .unwrap_or_else(|| now.saturating_sub(duration))
            + gap.unwrap_or(gst::ClockTime::ZERO);
        self.next_pts = Some(pts + duration);
        if gap.is_some() {
            // The timestamp jump comes from lost frames, never delivery latency.
            self.first_delivery = None;
            self.delivered = gst::ClockTime::ZERO;
            self.filtered_phase = 0.0;
        }
        let (first_clock, first_duration) = *self.first_delivery.get_or_insert_with(|| {
            self.last_update = now;
            (now, duration)
        });
        self.delivered += duration;
        let interval = now.saturating_sub(self.last_update);
        if interval < gst::ClockTime::SECOND {
            return (pts, None);
        }
        let elapsed = now.saturating_sub(first_clock);
        let delivered = self.delivered - first_duration;
        let phase = if delivered >= elapsed {
            std::time::Duration::from(delivered - elapsed).as_secs_f32()
        } else {
            -std::time::Duration::from(elapsed - delivered).as_secs_f32()
        };
        // Average packet jitter; a 30 s loop leaves 16.5 ms error at 550 ppm.
        self.filtered_phase += (phase - self.filtered_phase) * 0.1;
        let desired = (1.0 + self.filtered_phase / 30.0).clamp(0.998, 1.002);
        let step = std::time::Duration::from(interval).as_secs_f32() * 0.00005;
        self.rate = desired.clamp(self.rate - step, self.rate + step);
        self.last_update = now;
        (pts, Some(self.rate))
    }
}

pub(super) fn source(source: gst::Element) -> Result<gst::Element, EngineError> {
    let bin = gst::Bin::new();
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let capsfilter = make("capsfilter")?;
    let caps = "audio/x-raw,format=F32LE,layout=interleaved,rate=48000,channels=2"
        .parse::<gst::Caps>()
        .map_err(|error| EngineError::Internal(format!("ALSA drift caps: {error}")))?;
    capsfilter
        .set_property_checked("caps", &caps)
        .map_err(property_error)?;
    let rate = make("capssetter")?;
    rate.set_property_checked(
        "caps",
        gst::Caps::builder("audio/x-raw")
            .field("rate", 48000i32)
            .build(),
    )
    .map_err(property_error)?;
    let compensation = make("audioresample")?;
    let output_caps = make("capsfilter")?;
    output_caps
        .set_property_checked("caps", &caps)
        .map_err(property_error)?;
    bin.add_many([
        &source,
        &convert,
        &resample,
        &capsfilter,
        &rate,
        &compensation,
        &output_caps,
    ])
    .map_err(|error| EngineError::Internal(format!("add ALSA drift elements: {error}")))?;
    link(&source, &convert)?;
    link(&convert, &resample)?;
    link(&resample, &capsfilter)?;
    link(&capsfilter, &rate)?;
    link(&rate, &compensation)?;
    link(&compensation, &output_caps)?;

    let loss = capture_gap::track(&source)?;
    let normalize_loss = Arc::clone(&loss);
    rate.static_pad("src")
        .ok_or_else(|| EngineError::Internal("ALSA rate adapter has no src pad".into()))?
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buffer) = info.buffer_mut() {
                normalize_loss.lock().normalize(buffer);
                // Capture-clock PTS is invalid after rate relabelling. The output
                // owns time; retaining this PTS would trigger resampler flushes.
                let buffer = buffer.make_mut();
                buffer.set_pts(gst::ClockTime::NONE);
                buffer.set_dts(gst::ClockTime::NONE);
            }
            gst::PadProbeReturn::Ok
        });

    let output = output_caps
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("ALSA drift has no src pad".into()))?;
    let weak_output = output_caps.downgrade();
    let weak_rate = rate.downgrade();
    let state = Mutex::new((Drift::default(), 0u64));
    output.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let (Some(output), Some(rate), Some(buffer)) = (
            weak_output.upgrade(),
            weak_rate.upgrade(),
            info.buffer_mut(),
        ) else {
            return gst::PadProbeReturn::Remove;
        };
        let Some(now) = output.current_running_time() else {
            gst::element_error!(
                output,
                gst::StreamError::Failed,
                ("ALSA drift output has no clock")
            );
            return gst::PadProbeReturn::Drop;
        };
        let (frames, duration) = match u64::try_from(buffer.size() / 8).and_then(|frames| {
            u64::try_from(u128::from(frames) * 1_000_000_000 / 48000)
                .map(|ns| (frames, gst::ClockTime::from_nseconds(ns)))
        }) {
            Ok(timing) => timing,
            Err(error) => {
                gst::element_error!(
                    output,
                    gst::StreamError::Failed,
                    ("ALSA drift frame duration overflow: {error}")
                );
                return gst::PadProbeReturn::Drop;
            }
        };
        let mut state = state.lock();
        let gap = loss.lock().output(buffer);
        let (pts, adjustment) = state.0.update(now, duration, gap);
        let buffer = buffer.make_mut();
        buffer.set_pts(pts);
        buffer.set_duration(duration);
        if gap.is_some() {
            buffer.set_flags(gst::BufferFlags::DISCONT);
        }
        buffer.set_offset(state.1);
        state.1 += frames;
        buffer.set_offset_end(state.1);
        drop(state);
        // Rate CAPS reset audioresample's timestamp origin. The program timeline
        // instead follows every frame it actually delivered, including drains.
        if let Some(adjustment) = adjustment {
            let wanted = (48000.0 * f64::from(adjustment)).round().to_value();
            let wanted = match wanted.transform::<i32>().and_then(|value| {
                value
                    .get::<i32>()
                    .map_err(|error| gst::glib::bool_error!("{error}"))
            }) {
                Ok(wanted) => wanted,
                Err(error) => {
                    gst::element_error!(
                        output,
                        gst::StreamError::Failed,
                        ("ALSA drift rate conversion failed: {error}")
                    );
                    return gst::PadProbeReturn::Drop;
                }
            };
            rate.set_property(
                "caps",
                gst::Caps::builder("audio/x-raw")
                    .field("rate", wanted)
                    .build(),
            );
        }
        gst::PadProbeReturn::Ok
    });
    let ghost = gst::GhostPad::with_target(&output)
        .map_err(|error| EngineError::Internal(format!("ALSA drift output pad: {error}")))?;
    bin.add_pad(&ghost)
        .map_err(|error| EngineError::Internal(format!("add ALSA drift output: {error}")))?;
    Ok(bin.upcast())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_packet_delivery_offset_does_not_change_the_clock_rate() {
        let [early, late] = [1, 500].map(|first_delivery_ms| {
            let mut drift = Drift::default();
            let mut observed = Vec::new();
            for tick in 0..=600 {
                let now = gst::ClockTime::from_mseconds(first_delivery_ms + tick * 10);
                let (_, rate) = drift.update(now, gst::ClockTime::from_mseconds(10), None);
                if let Some(rate) = rate {
                    assert!(
                        (rate - 1.0).abs() <= f32::EPSILON,
                        "fixed delivery offset changed rate to {rate}"
                    );
                    observed.push(rate);
                }
            }
            assert!(
                !observed.is_empty(),
                "no rate update for initial delivery at {first_delivery_ms} ms"
            );
            observed
        });
        assert_eq!(early, late);
    }
}
