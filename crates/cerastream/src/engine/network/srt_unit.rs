//! One replaceable SRT input: the paced reader, its demuxer and a decoder per track.
//!
//! The outputs exist, and are linked, before anything arrives, so a late pad or event
//! can only reach the unit it came from. End of stream stops at the outputs. Whatever
//! ends this unit marks it broken, and `standby` builds another one.
//!
//! A bin of our own type, because the RK3588 audit refuses a plain `bin`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use cerastream_ipc::error::EngineError;
use gstreamer::{self as gst, glib, prelude::*, subclass::prelude::*};

use super::super::encode::{link, make, property_error};
use super::super::platform_plan::PlatformPlan;
use super::super::probe::{network_input_codec_token, NetworkCodecCell};
use super::paced_reader::{PacedReader, REDIAL_WAIT};
use super::{declared, network_pad_media, srt_source, NetworkMedia};
use cerastream_core::graph::properties::CheckedPropertyExt;
use cerastream_hal::platform::{Provider, Slot};
use parking_lot::Mutex;

pub(in crate::engine) const VIDEO: &str = "video";
pub(in crate::engine) const AUDIO: &str = "audio";
const AUDIO_ELEMENT: &str = "srt_audio_";

/// What a rebuild needs to make the same input again.
#[derive(Clone)]
pub(in crate::engine) struct SrtInput {
    pub(in crate::engine) port: u16,
    pub(in crate::engine) plan: PlatformPlan,
    /// Whether the program takes its sound from this input.
    pub(in crate::engine) audio: bool,
    pub(in crate::engine) codec: Option<Arc<NetworkCodecCell>>,
    #[cfg(test)]
    pub(in crate::engine) refuse_start: Arc<AtomicBool>,
}

/// The audio track in use, and the others in the order they came, each held by a probe.
#[derive(Default)]
struct AudioTracks {
    used: Option<gst::Pad>,
    spare: Vec<(gst::Pad, Option<gst::PadProbeId>)>,
    /// Whether the decoder of the track in use gave up.
    failed: bool,
    /// Tracks nobody uses any more, by [`track_name`], until the engine closes them.
    retired: Vec<String>,
}

/// Every element of a track carries this name and its own role after it.
fn track_name(output: &str, pad: &gst::Pad) -> String {
    format!("srt_{output}_{}", pad.name())
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct SrtUnit {
        pub(super) broken: AtomicBool,
        pub(super) video_taken: AtomicBool,
        pub(super) audio: Mutex<AudioTracks>,
        pub(super) latency_ms: AtomicU64,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SrtUnit {
        const NAME: &'static str = "CerastreamSrtUnit";
        type Type = super::SrtUnit;
        type ParentType = gst::Bin;
    }

    impl ObjectImpl for SrtUnit {}
    impl GstObjectImpl for SrtUnit {}
    impl ElementImpl for SrtUnit {}

    impl BinImpl for SrtUnit {
        fn handle_message(&self, message: gst::Message) {
            let gst::MessageView::Error(error) = message.view() else {
                self.parent_handle_message(message);
                return;
            };
            // A rebuild answers this error, so the program must not report it as its own.
            let what = if let Some(track) = audio_track(message.src()) {
                let mut tracks = self.audio.lock();
                let replaced = tracks
                    .used
                    .as_ref()
                    .is_none_or(|pad| track_name(AUDIO, pad) != track);
                if replaced {
                    return;
                }
                tracks.failed = true;
                "has no usable audio"
            } else {
                self.broken.store(true, Ordering::Release);
                "failed"
            };
            cerastream_core::jlog!(
                Warning,
                "SRT input {what}: {} ({:?})",
                error.error(),
                error.debug()
            );
        }
    }

    fn audio_track(src: Option<&gst::Object>) -> Option<String> {
        let mut current = src.cloned();
        while let Some(object) = current {
            let name = object.name();
            if name.starts_with(AUDIO_ELEMENT) {
                return name.rsplit_once('_').map(|(track, _)| track.to_string());
            }
            current = object.parent();
        }
        None
    }
}

glib::wrapper! {
    pub struct SrtUnit(ObjectSubclass<imp::SrtUnit>)
        @extends gst::Bin, gst::Element, gst::Object,
        @implements gst::ChildProxy;
}

impl SrtUnit {
    pub(in crate::engine) fn build(input: &SrtInput) -> Result<Self, EngineError> {
        let unit: Self = glib::Object::new();
        let source = srt_source(input.port)?;
        let demux = make("tsdemux")?;
        let wait_ms = [&source, &demux].map(|element| element.property::<i32>("latency"));
        let wait_ms = wait_ms
            .into_iter()
            .filter_map(|ms| u64::try_from(ms).ok())
            .sum();
        unit.imp().latency_ms.store(wait_ms, Ordering::Release);
        let reader = PacedReader::wrap(&source, REDIAL_WAIT)?;
        unit.add_many([reader.upcast_ref::<gst::Element>(), &demux])
            .map_err(|error| internal("add SRT reader", &error))?;
        link(reader.upcast_ref(), &demux)?;

        let outputs: &[&str] = if input.audio {
            &[VIDEO, AUDIO]
        } else {
            &[VIDEO]
        };
        for name in outputs {
            let output = gst::GhostPad::builder(gst::PadDirection::Src)
                .name(*name)
                .build();
            let ended = unit.downgrade();
            let is_video = *name == VIDEO;
            super::super::capture_eos::contain(output.upcast_ref(), move |_| {
                if let Some(unit) = ended.upgrade().filter(|_| is_video) {
                    unit.imp().broken.store(true, Ordering::Release);
                }
            });
            unit.add_pad(&output)
                .map_err(|error| internal("add SRT output", &error))?;
        }

        let (owner, taken) = (unit.downgrade(), input.clone());
        demux.connect_pad_added(move |_, pad| {
            if let Some(unit) = owner.upgrade() {
                unit.take_track(pad, &taken);
            }
        });
        let (owner, plan) = (unit.downgrade(), input.plan);
        demux.connect_pad_removed(move |_, pad| {
            if let Some(unit) = owner.upgrade() {
                unit.lose_track(pad, plan);
            }
        });
        Ok(unit)
    }

    pub(in crate::engine) fn broken(&self) -> bool {
        self.imp().broken.load(Ordering::Acquire)
    }

    /// Tell `switch` how long this input takes before its tracks exist. Silence and black
    /// flow without it, and the switch would let the first pictures go that much early.
    pub(in crate::engine) fn announce_latency(
        &self,
        switch: &gst::Element,
    ) -> Result<(), EngineError> {
        let latency = gst::ClockTime::from_mseconds(self.imp().latency_ms.load(Ordering::Acquire));
        switch
            .set_property_checked("min-upstream-latency", latency.nseconds())
            .map_err(property_error)
    }

    pub(in crate::engine) fn output(&self, name: &str) -> Option<gst::Pad> {
        self.static_pad(name)
    }

    #[cfg(test)]
    fn demux(unit: &impl IsA<gst::Bin>) -> gst::Element {
        unit.iterate_recurse()
            .into_iter()
            .map(Result::unwrap)
            .find(|element| element.factory().is_some_and(|f| f.name() == "tsdemux"))
            .expect("the SRT input has a demuxer")
    }

    /// The demuxer finds track `name` with `caps`, as a publisher would make it.
    #[cfg(test)]
    pub(in crate::engine) fn announce(
        unit: &impl IsA<gst::Bin>,
        name: &str,
        caps: &gst::Caps,
    ) -> gst::Pad {
        let template =
            gst::PadTemplate::new(name, gst::PadDirection::Src, gst::PadPresence::Always, caps)
                .unwrap();
        let track = gst::Pad::from_template(&template);
        Self::demux(unit).emit_by_name::<()>("pad-added", &[&track]);
        track
    }

    fn take_track(&self, pad: &gst::Pad, input: &SrtInput) {
        let imp = self.imp();
        let output = match network_pad_media(pad) {
            NetworkMedia::Video if !imp.video_taken.swap(true, Ordering::AcqRel) => {
                let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
                if let (Some(cell), Some(token)) =
                    (input.codec.as_ref(), network_input_codec_token(&caps))
                {
                    cell.resolve(token);
                }
                VIDEO
            }
            // The publisher replaced its video. A decoder must not run across that.
            NetworkMedia::Video => {
                drain(pad);
                imp.broken.store(true, Ordering::Release);
                return;
            }
            NetworkMedia::Audio if input.audio => {
                let mut tracks = imp.audio.lock();
                if tracks.used.is_some() {
                    tracks.spare.push((pad.clone(), drain(pad)));
                    return;
                }
                tracks.used = Some(pad.clone());
                AUDIO
            }
            _ => {
                drain(pad);
                return;
            }
        };
        if let Err(error) = self.decode(pad, output, input.plan) {
            self.refuse(output, &pad.name(), &error);
            drain(pad);
        }
    }

    /// Without its video a unit never shows a frame, and only a frame that stops would
    /// tell that it ended.
    fn refuse(&self, output: &str, track: &str, error: &EngineError) {
        cerastream_core::jlog!(Error, "SRT input cannot play its {track} track: {error}");
        if output == VIDEO {
            self.imp().broken.store(true, Ordering::Release);
        }
    }

    /// A changed track list adds its new tracks before the old ones go, so the sound moves
    /// to the next one here. Some publishers repeat an outdated list to every new reader:
    /// reconnecting for this would never end.
    fn lose_track(&self, pad: &gst::Pad, plan: PlatformPlan) {
        // Closing removes every pad too, and the unit then takes its elements down itself.
        if matches!(self.pending_state(), gst::State::Ready | gst::State::Null) {
            return;
        }
        let next = {
            let mut tracks = self.imp().audio.lock();
            tracks.spare.retain(|(spare, _)| spare != pad);
            if tracks.used.as_ref() != Some(pad) {
                return;
            }
            tracks.failed = false;
            let next = (!tracks.spare.is_empty()).then(|| tracks.spare.remove(0));
            tracks.used = next.as_ref().map(|(next, _)| next.clone());
            next
        };
        self.retire(track_name(AUDIO, pad));
        let Some((next, held)) = next else {
            return;
        };
        match self.decode(&next, AUDIO, plan) {
            Ok(()) => {
                if let Some(held) = held {
                    next.remove_probe(held);
                }
            }
            Err(error) => self.refuse(AUDIO, &next.name(), &error),
        }
    }

    /// Only listed here: this is the reader's thread, and a close can have to wait for a
    /// frame the switch holds.
    fn retire(&self, track: String) {
        self.imp().audio.lock().retired.push(track);
    }

    pub(in crate::engine) fn has_retired(&self) -> bool {
        !self.imp().audio.lock().retired.is_empty()
    }

    /// `close` says whether an element is confirmed closed. Until then it stays in the
    /// unit, whose own close takes it along, and the next call asks again.
    pub(in crate::engine) fn close_retired(&self, close: impl Fn(&gst::Element) -> bool) {
        let tracks = std::mem::take(&mut self.imp().audio.lock().retired);
        for track in tracks {
            // The decoder lets go of the queue's thread before that is waited for.
            let closed = ["decode", "parse", "queue"].iter().all(|role| {
                self.by_name(&format!("{track}_{role}"))
                    .is_none_or(|element| close(&element) && self.remove(&element).is_ok())
            });
            if !closed {
                self.retire(track);
            }
        }
    }

    fn decode(&self, pad: &gst::Pad, output: &str, plan: PlatformPlan) -> Result<(), EngineError> {
        let output = self
            .static_pad(output)
            .and_then(|pad| pad.downcast::<gst::GhostPad>().ok())
            .ok_or_else(|| EngineError::Internal("SRT input has no such output".into()))?;
        let audio = output.name() == AUDIO;
        let name = track_name(&output.name(), pad);
        // Each track gets its own thread, so one that has to wait cannot hold the other. The
        // switch holds every picture for the input's latency, and that has to fit in here.
        let queue = make("queue")?;
        let hold = gst::ClockTime::from_mseconds(2 * self.imp().latency_ms.load(Ordering::Acquire));
        queue
            .set_property_checked("name", format!("{name}_queue"))
            .and_then(|()| queue.set_property_checked("max-size-time", hold.nseconds()))
            .and_then(|()| queue.set_property_checked("max-size-buffers", 0u32))
            .map_err(property_error)?;
        self.add(&queue)
            .map_err(|error| internal("add SRT track queue", &error))?;
        let (entry, exit) = match (queue.static_pad("sink"), queue.static_pad("src")) {
            (Some(entry), Some(exit)) => (entry, exit),
            _ => return Err(EngineError::Internal("queue has no pads".into())),
        };
        if audio {
            let owner = self.downgrade();
            entry.add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                move |_, _| match owner.upgrade() {
                    // Its error must not travel up to the reader and take the video along.
                    Some(unit) if unit.imp().audio.lock().failed => gst::PadProbeReturn::Drop,
                    _ => gst::PadProbeReturn::Ok,
                },
            );
        }
        let feed = |sink: &gst::Pad| {
            exit.link(sink)
                .map(|_| ())
                .map_err(|error| internal("link SRT decoder", &error))
        };
        let decoder = match plan.provider(Slot::NetworkDecode) {
            Ok(Provider::Element(_)) => {
                let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
                let expose = |decoded: &gst::Pad| self.expose(&output, &name, decoded);
                declared::decode(self.upcast_ref(), &caps, plan, Some(&name), expose, feed)
            }
            _ => self.autoplug(&output, &name, feed),
        };
        let linked = decoder.and_then(|()| {
            queue
                .sync_state_with_parent()
                .map_err(|error| internal("start SRT track queue", &error))?;
            pad.link(&entry)
                .map_err(|error| internal("link SRT track", &error))?;
            Ok(())
        });
        if linked.is_err() {
            self.retire(name);
        }
        linked
    }

    /// A replaced sound track can have its decoder ready last. It must not take the output
    /// back, so the check and the hand-over are one step.
    fn expose(
        &self,
        output: &gst::GhostPad,
        track: &str,
        decoded: &gst::Pad,
    ) -> Result<(), EngineError> {
        let tracks = self.imp().audio.lock();
        let used = tracks.used.as_ref().map(|pad| track_name(AUDIO, pad));
        if output.name() == AUDIO && used.as_deref() != Some(track) {
            return Ok(());
        }
        output
            .set_target(Some(decoded))
            .map_err(|error| internal("expose SRT track", &error))
    }

    fn autoplug(
        &self,
        output: &gst::GhostPad,
        name: &str,
        feed: impl FnOnce(&gst::Pad) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let decode = make("decodebin")?;
        decode
            .set_property_checked("name", format!("{name}_decode"))
            .map_err(property_error)?;
        self.add(&decode)
            .map_err(|error| internal("add SRT decoder", &error))?;
        let (owner, output, name) = (self.downgrade(), output.downgrade(), name.to_string());
        decode.connect_pad_added(move |_, decoded| {
            let (Some(unit), Some(output)) = (owner.upgrade(), output.upgrade()) else {
                return;
            };
            if let Err(error) = unit.expose(&output, &name, decoded) {
                unit.refuse(&output.name(), &name, &error);
            }
        });
        decode
            .sync_state_with_parent()
            .map_err(|error| internal("start SRT decoder", &error))?;
        let sink = decode
            .static_pad("sink")
            .ok_or_else(|| EngineError::Internal("decodebin has no sink pad".into()))?;
        feed(&sink)
    }
}

/// A track nobody takes must not answer `not-linked`: with no other track that ends the reader.
fn drain(pad: &gst::Pad) -> Option<gst::PadProbeId> {
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        |_, _| gst::PadProbeReturn::Drop,
    )
}

fn internal(what: &str, error: &dyn std::fmt::Display) -> EngineError {
    EngineError::Internal(format!("{what}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cerastream_hal::HardwareKind;

    fn unit(kind: HardwareKind) -> SrtUnit {
        gst::init().unwrap();
        SrtUnit::build(&SrtInput {
            port: 4001,
            plan: PlatformPlan::new(kind),
            audio: true,
            codec: None,
            refuse_start: Arc::default(),
        })
        .unwrap()
    }

    fn caps(media: &str) -> gst::Caps {
        gst::Caps::builder(media).build()
    }

    fn decoder(unit: &SrtUnit, track: &str) -> gst::Element {
        unit.by_name(&format!("srt_{track}_decode")).unwrap()
    }

    #[test]
    fn a_replaced_sound_track_cannot_touch_the_one_in_use() {
        let unit = unit(HardwareKind::Generic);
        let opus = caps("audio/x-opus");
        let old = SrtUnit::announce(&unit, "audio_0_0042", &opus);
        let replaced = decoder(&unit, "audio_audio_0_0042");
        SrtUnit::announce(&unit, "audio_1_0042", &opus);
        SrtUnit::demux(&unit).emit_by_name::<()>("pad-removed", &[&old]);
        let used = decoder(&unit, "audio_audio_1_0042");
        let ready = |decoder: &gst::Element| {
            let sound = gst::ElementFactory::make("identity").build().unwrap();
            unit.add(&sound).unwrap();
            let sound = sound.static_pad("src").unwrap();
            decoder.emit_by_name::<()>("pad-added", &[&sound]);
            sound
        };
        let current = ready(&used);
        ready(&replaced);
        let output = unit.output(AUDIO).unwrap().downcast::<gst::GhostPad>();
        assert_eq!(output.unwrap().target(), Some(current));

        let late = gst::ElementFactory::make("identity")
            .name("srt_audio_audio_0_0042_late")
            .build()
            .unwrap();
        unit.add(&late).unwrap();
        gst::element_error!(late, gst::StreamError::Failed, ("a late error"));
        assert!(
            !unit.imp().audio.lock().failed,
            "the new track is not blamed"
        );
        gst::element_error!(used, gst::StreamError::Failed, ("its own error"));
        assert!(unit.imp().audio.lock().failed);
        assert!(!unit.broken());
        unit.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn a_replaced_sound_track_stays_until_its_close_is_confirmed() {
        let unit = unit(HardwareKind::Generic);
        let opus = caps("audio/x-opus");
        let old = SrtUnit::announce(&unit, "audio_0_0042", &opus);
        let replaced = decoder(&unit, "audio_audio_0_0042");
        SrtUnit::announce(&unit, "audio_1_0042", &opus);
        SrtUnit::demux(&unit).emit_by_name::<()>("pad-removed", &[&old]);

        unit.close_retired(|_| false);
        assert!(unit.has_retired(), "the next look asks again");
        assert!(replaced.parent().is_some(), "and the unit still owns it");
        unit.close_retired(|element| element.set_state(gst::State::Null).is_ok());
        assert!(!unit.has_retired());
        assert!(replaced.parent().is_none());
        assert!(unit.by_name("srt_audio_audio_0_0042_queue").is_none());
        let used = decoder(&unit, "audio_audio_1_0042");
        assert!(used.parent().is_some(), "the track in use stays");
        unit.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn video_that_cannot_be_shown_ends_its_input_and_sound_does_not() {
        let refused = unit(HardwareKind::Rk3588);
        SrtUnit::announce(&refused, "audio_0_0042", &caps("audio/x-opus"));
        assert!(!refused.broken(), "the video plays on without it");
        SrtUnit::announce(&refused, "video_0_0041", &caps("video/x-vp9"));
        assert!(refused.broken(), "nothing decodes it");

        let unshown = unit(HardwareKind::Generic);
        SrtUnit::announce(&unshown, "video_0_0041", &caps("video/x-h264"));
        assert!(!unshown.broken());
        let [media, taken] = ["identity", "fakesink"]
            .map(|factory| gst::ElementFactory::make(factory).build().unwrap());
        unshown.add_many([&media, &taken]).unwrap();
        media.link(&taken).unwrap();
        decoder(&unshown, "video_video_0_0041")
            .emit_by_name::<()>("pad-added", &[&media.static_pad("src").unwrap()]);
        assert!(unshown.broken(), "its decoder has no way out");
        for unit in [refused, unshown] {
            unit.set_state(gst::State::Null).unwrap();
        }
    }
}
