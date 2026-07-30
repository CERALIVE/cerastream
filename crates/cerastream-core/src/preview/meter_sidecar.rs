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

    /// What ONE pass over the pipeline bus yielded.
    ///
    /// The sidecar has TWO interested readers on a single bus — the device-error
    /// check and the level poll — and a `GstBus` pop is destructive not just for
    /// the message it returns but for every message it walks past:
    /// `gst_bus_timed_pop_filtered` unrefs each non-matching message while it
    /// searches for the mask. Two type-filtered drains therefore cannibalise each
    /// other. Polling errors first (as [`AudioMeterHost::tick`] does) looped until
    /// the bus was empty and threw away EVERY queued `level` message, so the meter
    /// starved on a card that was clocking audio perfectly well.
    ///
    /// One unfiltered drain, classified here, is the only safe discipline. Anything
    /// added to this pipeline that also wants bus messages must be routed through
    /// this struct — never through a second filtered pop.
    ///
    /// [`AudioMeterHost::tick`]: crate::preview::AudioMeterHost::tick
    #[derive(Default)]
    struct BusDrain {
        /// An ERROR was posted: the in-band "this device is gone" signal.
        errored: bool,
        /// The most recent reading. Only the latest matters — the meter publishes at
        /// ≤10 Hz and a backlog of older levels is stale by definition.
        level: Option<AudioLevel>,
    }

    /// A realized `alsasrc → level → fakesink` sidecar. Implements [`MeterSidecar`]:
    /// `open` brings it to PLAYING (acquiring the ALSA handle) with a bounded wait
    /// that distinguishes a real open from an `EBUSY`; `close` returns it to NULL
    /// with a bounded join (fail-closed — an un-released device is reported as
    /// still held, never optimistically "released"); `poll_level` and
    /// `take_device_error` both read from the single shared [`BusDrain`].
    pub struct MeterSidecarPipeline {
        realized: RealizedGraph,
        device: String,
        open: bool,
        drain: BusDrain,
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
                drain: BusDrain::default(),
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
        fn play_bounded(&mut self) -> bool {
            let pipeline = self.realized.pipeline().clone();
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
            !self.take_error()
        }

        /// Pop EVERY queued bus message exactly once and file it under
        /// [`BusDrain`]. Deliberately UNFILTERED — see [`BusDrain`].
        fn drain_bus(&mut self) {
            let Some(bus) = self.realized.pipeline().bus() else {
                return;
            };
            while let Some(msg) = bus.pop() {
                match msg.view() {
                    gst::MessageView::Error(_) => self.drain.errored = true,
                    gst::MessageView::Element(_) => {
                        if let Some(level) = msg.structure().and_then(AudioLevel::from_structure) {
                            self.drain.level = Some(level);
                        }
                    }
                    _ => {}
                }
            }
        }

        /// Drain the bus and take the error flag, LEAVING any reading the same pass
        /// collected for [`MeterSidecar::poll_level`].
        fn take_error(&mut self) -> bool {
            self.drain_bus();
            std::mem::take(&mut self.drain.errored)
        }

        /// Discard everything queued, including a reading from the handle we are
        /// about to replace: a reopen must inherit neither the dead device's error
        /// nor its last level.
        fn flush_bus(&mut self) {
            self.drain_bus();
            self.drain = BusDrain::default();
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
            self.flush_bus();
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
            self.drain_bus();
            self.drain.level.take()
        }

        fn is_open(&self) -> bool {
            self.open
        }

        fn take_device_error(&mut self) -> bool {
            self.take_error()
        }
    }

    impl Drop for MeterSidecarPipeline {
        fn drop(&mut self) {
            let _ = Self::release_bounded(self.realized.pipeline());
        }
    }

    #[cfg(test)]
    mod tests {
        use std::time::{Duration, Instant};

        use super::*;
        use crate::graph::spec::ElementSpec;

        /// Enough `audiotestsrc` buffers (1024 samples @ 44.1 kHz ⇒ ~23 ms each) to
        /// cross the `level` element's 100 ms post interval many times over.
        const TONE_BUFFERS: u32 = 200;

        const DRAIN_BUDGET: Duration = Duration::from_secs(5);

        /// The production sidecar over a FINITE, non-live tone instead of a capture
        /// device. Only element 0 changes: the real `level` properties, the real
        /// links, the real `fakesink`, and every line of the bus-draining code under
        /// test are untouched.
        ///
        /// A finite source is what makes the assertion below exact rather than timed
        /// — once it has run dry, nothing can post to the bus, so what a poll finds
        /// is decided entirely by the drain discipline.
        fn finite_tone_sidecar() -> Option<MeterSidecarPipeline> {
            gst::init().ok()?;
            for factory in ["audiotestsrc", "level", "fakesink"] {
                if gst::ElementFactory::find(factory).is_none() {
                    eprintln!("skipping: '{factory}' is not installed");
                    return None;
                }
            }
            let mut spec = build_meter_sidecar_spec("unused");
            spec.elements[0] = ElementSpec::new("audiotestsrc")
                .with_name(super::super::names::SRC)
                .prop("is-live", "false")
                .prop("num-buffers", TONE_BUFFERS.to_string());
            let mut me = MeterSidecarPipeline {
                realized: RealizedGraph::realize(&spec).ok()?,
                device: "audiotestsrc".to_string(),
                open: false,
                drain: BusDrain::default(),
            };
            me.open = me.play_bounded();
            me.open.then_some(me)
        }

        /// The regression this file exists for. `AudioMeterHost::tick` asks for the
        /// device error BEFORE the level, and a type-filtered `GstBus` pop unrefs
        /// every message it walks past — so the error poll used to destroy the whole
        /// `level` backlog and the meter starved on a healthy card forever.
        ///
        /// The pass condition is a pair, and the second half is what makes it exact:
        /// `first` proves the error poll left a reading behind, and `second` being
        /// empty proves NOTHING was producing at the time — so `first` cannot have
        /// been a lucky race against a live source.
        #[test]
        fn polling_for_a_device_error_does_not_consume_the_queued_levels() {
            let Some(mut sidecar) = finite_tone_sidecar() else {
                return;
            };

            let deadline = Instant::now() + DRAIN_BUDGET;
            loop {
                let errored = sidecar.take_device_error();
                let first = sidecar.poll_level();
                sidecar.take_device_error();
                let second = sidecar.poll_level();

                match (&first, &second) {
                    (Some(level), None) => {
                        assert!(
                            !level.rms_db.is_empty() && level.is_valid(),
                            "a reading must carry real per-channel dBFS, got {level:?}"
                        );
                        return;
                    }
                    // Still rendering: a fresh reading arrived between the polls, so
                    // this round proves nothing either way. Try again once it is dry.
                    (Some(_), Some(_)) => {}
                    (None, _) => assert!(
                        Instant::now() < deadline,
                        "the error poll consumed every queued level: a drained source \
                         left {TONE_BUFFERS} buffers' worth of `level` messages on the \
                         bus and the sidecar reported none (device error: {errored})"
                    ),
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// A reopen must not serve the replaced handle's last reading: after
        /// `flush_bus` the meter has to earn a fresh sample, or a dead card would
        /// look alive on the strength of a stale level.
        #[test]
        fn a_reopen_discards_the_previous_handles_queued_level() {
            let Some(mut sidecar) = finite_tone_sidecar() else {
                return;
            };
            std::thread::sleep(Duration::from_millis(300));

            assert!(sidecar.open(), "the tone source reopens");
            assert!(
                sidecar.drain.level.is_none(),
                "a reopen must start with no carried-over reading"
            );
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
