//! The always-on meter's idle **sidecar** pipeline (ADR-0007): `alsasrc → level →
//! fakesink` on the selected ALSA device. [`build_meter_sidecar_spec`] is pure
//! `GraphSpec` surgery (unit tested without gst); the feature-gated live
//! [`MeterSidecarPipeline`] realizes it, opens/closes the single ALSA handle with a
//! bounded NULL join (mirroring [`super::idle`]'s fail-closed release), and drains
//! the `level` element's bus messages into [`super::levels::AudioLevel`] samples —
//! the source of the idle-meter levels the [`super::audio_meter::AudioMeterHost`]
//! throttles to ≤10 Hz.

use crate::graph::spec::{ElementSpec, GraphSpec};

/// The `level` element's post interval (100 ms ⇒ ≤10 Hz), matching the streaming
/// leg's `splice_audio_level` and the throttle's `MIN_EMIT_INTERVAL_US`.
const LEVEL_INTERVAL_NS: &str = "100000000";

mod names {
    pub const SRC: &str = "meter_alsasrc";
    pub const LEVEL: &str = "meter_level";
    pub const SINK: &str = "meter_sink";
}

/// Build the idle meter sidecar spec for the selected ALSA `device`
/// (`hw:CARD=…`): `alsasrc → level(post-messages) → fakesink`. The `alsasrc` is
/// `provide-clock=false` so the headless sidecar never becomes the pipeline clock
/// master, and low-latency buffered so a device open is fast to release.
#[must_use]
pub fn build_meter_sidecar_spec(device: &str) -> GraphSpec {
    let mut g = GraphSpec::new();
    let src = g.push(
        ElementSpec::new("alsasrc")
            .with_name(names::SRC)
            .prop("device", device)
            .prop("provide-clock", "false")
            .prop("buffer-time", "50000"),
    );
    let level = g.push(
        ElementSpec::new("level")
            .with_name(names::LEVEL)
            .prop("post-messages", "true")
            .prop("interval", LEVEL_INTERVAL_NS),
    );
    g.link(src, level);
    let sink = g.push(
        ElementSpec::new("fakesink")
            .with_name(names::SINK)
            .prop("sync", "false")
            .prop("async", "false"),
    );
    g.link(level, sink);
    g
}

#[cfg(feature = "gst")]
pub use live::MeterSidecarPipeline;

#[cfg(feature = "gst")]
mod live {
    use gstreamer as gst;
    use gstreamer::prelude::*;

    use super::build_meter_sidecar_spec;
    use crate::graph::{GraphError, RealizedGraph};
    use crate::preview::audio_lease::{REACQUIRE_TIMEOUT, RELEASE_TIMEOUT};
    use crate::preview::audio_meter::MeterSidecar;
    use crate::preview::levels::AudioLevel;

    /// A realized `alsasrc → level → fakesink` sidecar. Implements [`MeterSidecar`]:
    /// `open` brings it to PLAYING (acquiring the ALSA handle) with a bounded wait
    /// that distinguishes a real open from an `EBUSY`; `close` returns it to NULL
    /// with a bounded join (fail-closed — an un-released device is reported as
    /// still held, never optimistically "released"); `poll_level` drains the
    /// `level` element's bus messages.
    pub struct MeterSidecarPipeline {
        realized: RealizedGraph,
        device: String,
        open: bool,
    }

    impl MeterSidecarPipeline {
        /// Realize the sidecar for `device` (`hw:CARD=…`) WITHOUT starting it.
        ///
        /// # Errors
        /// Propagates [`GraphError`] from realization (missing `alsasrc`/`level`).
        pub fn realize(device: &str) -> Result<Self, GraphError> {
            let realized = RealizedGraph::realize(&build_meter_sidecar_spec(device))?;
            Ok(Self {
                realized,
                device: device.to_string(),
                open: false,
            })
        }

        /// Realize and open the sidecar in one step (the always-on idle default).
        ///
        /// # Errors
        /// Propagates [`GraphError`] from realization.
        pub fn realize_open(device: &str) -> Result<Self, GraphError> {
            let mut me = Self::realize(device)?;
            me.open = me.play_bounded();
            Ok(me)
        }

        /// Bring the pipeline to PLAYING within [`REACQUIRE_TIMEOUT`], returning
        /// `true` only if it confirmed PLAYING with no `Busy`/error posted — the
        /// device is held. A slow async preroll with no error also counts as held.
        fn play_bounded(&self) -> bool {
            let pipeline = self.realized.pipeline();
            if pipeline.set_state(gst::State::Playing).is_err() {
                return false;
            }
            let clock = gst::ClockTime::from_nseconds(
                u64::try_from(REACQUIRE_TIMEOUT.as_nanos()).unwrap_or(u64::MAX),
            );
            let (res, current, _) = pipeline.state(clock);
            if res.is_ok() && current == gst::State::Playing {
                return true;
            }
            !self.has_bus_error()
        }

        fn has_bus_error(&self) -> bool {
            let Some(bus) = self.realized.pipeline().bus() else {
                return false;
            };
            let mut errored = false;
            while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
                if let gst::MessageView::Error(_) = msg.view() {
                    errored = true;
                }
            }
            errored
        }

        /// Drive `pipeline` to NULL under [`RELEASE_TIMEOUT`], reporting whether it
        /// positively reached it.
        ///
        /// The state change runs on a scratch thread because it is not bounded by
        /// GStreamer: an `alsasrc` whose device was unplugged can sit in its read
        /// retry loop, and the engine drives the meter from the same single
        /// supervision thread as the video capture rebind — so a blocking release
        /// here would stall every other tick-driven recovery.
        fn release_bounded(pipeline: &gst::Pipeline) -> bool {
            let pipeline = pipeline.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let reached = pipeline.set_state(gst::State::Null).is_ok()
                    && pipeline.current_state() == gst::State::Null;
                let _ = tx.send(reached);
            });
            matches!(rx.recv_timeout(RELEASE_TIMEOUT), Ok(true))
        }

        /// The device string this sidecar opens (`hw:CARD=…`).
        #[must_use]
        pub fn device(&self) -> &str {
            &self.device
        }
    }

    impl MeterSidecar for MeterSidecarPipeline {
        fn open(&mut self) -> bool {
            // Re-acquiring the device means a full NULL -> PLAYING cycle, never a
            // bare re-assert of PLAYING: `set_state(Playing)` on a pipeline already
            // in PLAYING succeeds without touching the device, so an `alsasrc` still
            // holding a handle to a removed (and since recreated) node would report a
            // healthy reopen while reading the dead handle forever. Cycling through
            // NULL forces `alsasrc` to close and reopen the ALSA device.
            let released = self.close();
            // Fail closed: a handle we could not release must not be reported as a
            // fresh open, or the lease re-enters `IdleMeter` on a dead device.
            if !released && self.open {
                return false;
            }
            // Discard the dead device's errors before replaying. GStreamer does not
            // flush the bus on a state change, so an ERROR posted when the node
            // disappeared would otherwise still be queued and `take_device_error`
            // would tear the fresh handle straight back down.
            let _ = self.has_bus_error();
            self.open = self.play_bounded();
            self.open
        }

        fn close(&mut self) -> bool {
            let released = Self::release_bounded(self.realized.pipeline());
            if released {
                self.open = false;
            }
            released
        }

        fn poll_level(&mut self) -> Option<AudioLevel> {
            if !self.open {
                return None;
            }
            let bus = self.realized.pipeline().bus()?;
            let mut latest = None;
            while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Element]) {
                if let Some(s) = msg.structure() {
                    if let Some(level) = AudioLevel::from_structure(s) {
                        latest = Some(level);
                    }
                }
            }
            latest
        }

        fn is_open(&self) -> bool {
            self.open
        }

        fn take_device_error(&mut self) -> bool {
            self.has_bus_error()
        }
    }

    impl Drop for MeterSidecarPipeline {
        fn drop(&mut self) {
            let _ = Self::release_bounded(self.realized.pipeline());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_spec_is_alsasrc_level_fakesink_on_the_device() {
        let g = build_meter_sidecar_spec("hw:CARD=usbaudio");
        let src = g
            .elements
            .iter()
            .find(|e| e.factory == "alsasrc")
            .expect("sidecar opens an alsasrc");
        assert_eq!(
            src.prop_value("device"),
            Some("hw:CARD=usbaudio"),
            "the sidecar opens the selected ALSA device"
        );
        let level = g
            .elements
            .iter()
            .find(|e| e.factory == "level")
            .expect("sidecar taps a level element");
        assert_eq!(level.prop_value("post-messages"), Some("true"));
        assert_eq!(
            level.prop_value("interval"),
            Some("100000000"),
            "the level posts at 10 Hz, matching the throttle"
        );
        assert!(
            g.elements.iter().any(|e| e.factory == "fakesink"),
            "the sidecar terminates in a fakesink (headless meter)"
        );
    }

    #[test]
    fn sidecar_spec_is_fully_linked_src_to_sink() {
        let g = build_meter_sidecar_spec("hw:CARD=usbaudio");
        for (i, e) in g.elements.iter().enumerate() {
            if e.factory != "fakesink" {
                assert!(
                    g.links.iter().any(|l| l.from == i),
                    "element {i} ({}) has no outgoing link",
                    e.factory
                );
            }
        }
    }
}
