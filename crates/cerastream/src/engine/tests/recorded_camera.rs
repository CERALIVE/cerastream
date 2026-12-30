//! A stand-in USB camera's pictures, encoded once before a test runs and sent one
//! per frame of a live tick. A real camera encodes in its own hardware. A software
//! encoder on the streaming thread can fall behind the clock on a small host, so
//! that every picture arrives late, and closing the camera waits on its frame.

use super::*;
use gstreamer::glib;
use gstreamer::subclass::prelude::*;

/// The camera's pacing frames: tiny, so pacing costs nothing.
pub(super) const TICK: &str = "video/x-raw,format=I420,width=16,height=16,framerate=30/1";

// The default remains fixed at 30; a tagged 60 Hz source requests 60 explicitly.
const TICKS: &str = "video/x-raw,format=I420,width=16,height=16,framerate=(fraction){30/1,60/1}";

/// The caps a camera offers for one mode, and that mode's access units.
pub(super) type Recording = (gst::Caps, Vec<gst::Buffer>);

/// The modes of one camera, and how many pictures it has sent, over all the times it was opened.
pub(super) type Marks = (Vec<Recording>, &'static AtomicUsize);

/// Check the negotiated program encoder output, independently of the camera and status.
pub(super) fn check_program(engine: &Engine, size: &str, rate: i32) {
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    let encoder = session.encoder.as_ref().expect("transcoded program");
    let caps = encoder.static_pad("src").unwrap().current_caps().unwrap();
    assert!(caps.is_fixed(), "{caps}");
    let row = caps.structure(0).unwrap();
    let width = row.get::<i32>("width").unwrap();
    let height = row.get::<i32>("height").unwrap();
    let fps = row.get::<gst::Fraction>("framerate").unwrap();
    assert_eq!(format!("{width}x{height}"), size, "{caps}");
    assert_eq!(fps, gst::Fraction::new(rate, 1), "{caps}");
    assert_eq!(session.encode_resolution, size);
    assert_eq!(session.encode_framerate, f64::from(rate));
}

/// The first `frames` access units of `chain`, from raw caps to encoded caps,
/// with the caps the encoder sent them with.
pub(super) fn record(chain: &str, frames: usize) -> Recording {
    record_pattern(chain, frames, "smpte")
}

pub(super) fn record_pattern(chain: &str, frames: usize, pattern: &str) -> Recording {
    let pipeline = gst::parse::launch(&format!(
        "videotestsrc pattern={pattern} num-buffers={frames} ! {chain} ! appsink name=units sync=false"
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = pipeline
        .by_name("units")
        .unwrap()
        .downcast::<gstreamer_app::AppSink>()
        .unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    let samples: Vec<gst::Sample> = std::iter::from_fn(|| sink.pull_sample().ok()).collect();
    pipeline.set_state(gst::State::Null).unwrap();
    let units: Vec<gst::Buffer> = samples
        .iter()
        .filter_map(|sample| sample.buffer_owned())
        .collect();
    assert_eq!(units.len(), frames, "{chain} recorded");
    let caps = samples.first().and_then(|sample| sample.caps_owned());
    (caps.unwrap(), units)
}

mod encoder {
    use super::*;
    use gstreamer_base::subclass::base_transform::{InputBuffer, PrepareOutputBufferSuccess};
    use gstreamer_base::subclass::prelude::*;
    use gstreamer_base::subclass::BaseTransformMode;

    const ANY_CODEC: &str = "video/x-h264; video/x-h265";

    /// Sends the recorded access units of the mode the leg negotiated, one per pacing
    /// frame.
    #[derive(Default)]
    pub struct Encoder {
        pub(super) recordings: parking_lot::Mutex<Vec<Recording>>,
        pub(super) any_mode: std::sync::atomic::AtomicBool,
        /// Goes on where the last camera that counts here stopped, instead of at the first unit.
        pub(super) sent: parking_lot::Mutex<Option<&'static AtomicUsize>>,
        units: parking_lot::Mutex<(Vec<gst::Buffer>, usize)>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Encoder {
        const NAME: &'static str = "CerastreamRecordedCameraEncoder";
        type Type = super::StandInEncoder;
        type ParentType = gstreamer_base::BaseTransform;
    }
    impl ObjectImpl for Encoder {}
    impl GstObjectImpl for Encoder {}
    impl ElementImpl for Encoder {
        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: std::sync::OnceLock<Vec<gst::PadTemplate>> =
                std::sync::OnceLock::new();
            TEMPLATES.get_or_init(|| {
                [
                    ("sink", gst::PadDirection::Sink, TICKS.parse().unwrap()),
                    (
                        "src",
                        gst::PadDirection::Src,
                        "video/x-h264;video/x-h265;image/jpeg".parse().unwrap(),
                    ),
                ]
                .map(|(name, direction, caps): (_, _, gst::Caps)| {
                    gst::PadTemplate::new(name, direction, gst::PadPresence::Always, &caps).unwrap()
                })
                .to_vec()
            })
        }
    }

    fn mode(caps: &gst::CapsRef) -> Option<(&str, i32, i32)> {
        let mode = caps.structure(0)?;
        Some((
            mode.name().as_str(),
            mode.get::<i32>("width").ok()?,
            mode.get::<i32>("height").ok()?,
        ))
    }

    impl Encoder {
        /// The recorded modes first, so an open request settles on one of them.
        fn offered(&self) -> gst::Caps {
            let mut offered = gst::Caps::new_empty();
            let caps = offered.get_mut().unwrap();
            for (recorded, _) in self.recordings.lock().iter() {
                caps.append(recorded.clone());
            }
            if self.any_mode.load(std::sync::atomic::Ordering::Relaxed) {
                caps.append(ANY_CODEC.parse().unwrap());
            }
            offered
        }
    }

    impl BaseTransformImpl for Encoder {
        const MODE: BaseTransformMode = BaseTransformMode::NeverInPlace;
        const PASSTHROUGH_ON_SAME_CAPS: bool = false;
        const TRANSFORM_IP_ON_PASSTHROUGH: bool = false;

        fn transform_caps(
            &self,
            direction: gst::PadDirection,
            _: &gst::Caps,
            filter: Option<&gst::Caps>,
        ) -> Option<gst::Caps> {
            let other = match direction {
                gst::PadDirection::Sink => self.offered(),
                _ => TICKS.parse().unwrap(),
            };
            Some(filter.map_or(other.clone(), |filter| {
                filter.intersect_with_mode(&other, gst::CapsIntersectMode::First)
            }))
        }

        fn set_caps(&self, _: &gst::Caps, outcaps: &gst::Caps) -> Result<(), gst::LoggableError> {
            let wanted = mode(outcaps);
            let units = self
                .recordings
                .lock()
                .iter()
                .find(|(recorded, _)| wanted.is_some() && mode(recorded) == wanted)
                .map(|(_, units)| units.clone())
                .ok_or_else(|| gst::loggable_error!(gst::CAT_RUST, "no recording of {outcaps}"))?;
            *self.units.lock() = (units, 0);
            Ok(())
        }

        fn prepare_output_buffer(
            &self,
            frame: InputBuffer,
        ) -> Result<PrepareOutputBufferSuccess, gst::FlowError> {
            let frame = match frame {
                InputBuffer::Writable(frame) => &*frame,
                InputBuffer::Readable(frame) => frame,
            };
            let mut units = self.units.lock();
            let (recorded, next) = &mut *units;
            let sent = self
                .sent
                .lock()
                .map(|own| own.fetch_add(1, Ordering::SeqCst));
            let mut unit = recorded
                .get(sent.unwrap_or(*next) % recorded.len().max(1))
                .ok_or(gst::FlowError::NotNegotiated)?
                .copy();
            *next += 1;
            let timed = unit.make_mut();
            timed.set_pts(frame.pts());
            timed.set_dts(frame.dts());
            timed.set_duration(frame.duration());
            Ok(PrepareOutputBufferSuccess::Buffer(unit))
        }

        fn transform(
            &self,
            _: &gst::Buffer,
            _: &mut gst::BufferRef,
        ) -> Result<gst::FlowSuccess, gst::FlowError> {
            Ok(gst::FlowSuccess::Ok)
        }
    }
}

glib::wrapper! {
    pub struct StandInEncoder(ObjectSubclass<encoder::Encoder>)
        @extends gstreamer_base::BaseTransform, gst::Element, gst::Object;
}

/// With `any_mode`, a leg asking for an unrecorded mode links, and is refused once
/// it negotiates, as by a camera without that mode. Without it the camera offers
/// only what it sends, as an encoder fed one fixed picture size does.
pub(super) fn replaying(recordings: Vec<Recording>, any_mode: bool) -> gst::Element {
    let encoder = glib::Object::new::<StandInEncoder>();
    *encoder.imp().recordings.lock() = recordings;
    encoder
        .imp()
        .any_mode
        .store(any_mode, std::sync::atomic::Ordering::Relaxed);
    encoder.upcast()
}

fn encoder_of(bin: &gst::Bin) -> StandInEncoder {
    let mut elements = bin.children().into_iter();
    let encoder = elements.find_map(|own| own.downcast::<StandInEncoder>().ok());
    encoder.expect("the camera replays its recordings")
}

/// The camera built on `bin` sends these pictures, and counts them.
pub(super) fn send(bin: &gst::Bin, (recordings, sent): Marks) {
    let encoder = encoder_of(bin);
    *encoder.imp().recordings.lock() = recordings;
    *encoder.imp().sent.lock() = Some(sent);
}

/// The camera built on `bin` has only modes with these `sizes` from now on.
pub(super) fn keep_sizes(bin: &gst::Bin, sizes: &[(u32, u32)]) {
    let encoder = encoder_of(bin);
    encoder.imp().recordings.lock().retain(|(caps, _)| {
        let own = caps.structure(0).unwrap();
        let length = |name| own.get::<i32>(name).unwrap().unsigned_abs();
        sizes.contains(&(length("width"), length("height")))
    });
}
