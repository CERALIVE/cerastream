//! Clock compensation element: one native resampler that keeps its filter
//! history across rate changes, which stock `audioresample` resets.

use std::sync::LazyLock;

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer_base as gst_base;

pub(super) const FACTORY: &str = "cerastreamdriftresample";

glib::wrapper! {
    pub struct DriftResampler(ObjectSubclass<imp::DriftResampler>)
        @extends gst_base::BaseTransform, gst::Element, gst::Object;
}

/// Register the in-process factory once. The RK3588 audit checks elements by factory.
pub(super) fn register() -> Result<(), glib::BoolError> {
    static REGISTERED: LazyLock<Result<(), glib::BoolError>> = LazyLock::new(|| {
        gst::Element::register(
            None,
            FACTORY,
            gst::Rank::NONE,
            DriftResampler::static_type(),
        )
    });
    REGISTERED.clone()
}

mod imp {
    use super::super::resampler::{Resampler, FRAME_BYTES, PROGRAM_RATE};
    use super::*;
    use gst::subclass::prelude::*;
    use gst_base::prelude::*;
    use gst_base::subclass::base_transform::{BaseTransformMode, GenerateOutputSuccess};
    use gst_base::subclass::prelude::*;
    use parking_lot::Mutex;

    /// The controller's correction range around the program rate.
    fn input_rates() -> glib::SendValue {
        gst::IntRange::new(47_904, 48_096).to_send_value()
    }

    /// `None` only while stopped.
    #[derive(Default)]
    pub struct DriftResampler {
        state: Mutex<Option<Resampler>>,
    }

    impl DriftResampler {
        /// Forget the old waveform. The negotiated rate stays in force.
        fn restart(&self) -> Result<(), glib::BoolError> {
            let mut state = self.state.lock();
            let rate = state.as_ref().map_or(PROGRAM_RATE, Resampler::rate);
            *state = Some(Resampler::new(rate)?);
            Ok(())
        }

        fn resample(&self, input: &gst::BufferRef) -> Result<Option<gst::Buffer>, glib::BoolError> {
            let input = input.map_readable()?;
            let mut state = self.state.lock();
            let resampler = state
                .as_mut()
                .ok_or_else(|| glib::bool_error!("the drift resampler is stopped"))?;
            let size = resampler.output_size(&input)?;
            let mut output = gst::Buffer::with_size(size)?;
            resampler.process(&input, &mut output.make_mut().map_writable()?)?;
            Ok((size > 0).then_some(output))
        }

        /// Push the samples the filter still holds by following them with silence.
        fn drain(&self) -> Result<(), glib::BoolError> {
            let held = self.state.lock().as_mut().map(Resampler::latency_frames);
            let Some(held) = held else {
                return Ok(());
            };
            let mut silence = gst::Buffer::with_size(held * FRAME_BYTES)?;
            silence
                .make_mut()
                .memset(.., 0)
                .map_err(|_| glib::bool_error!("cannot clear the final padding"))?;
            let Some(tail) = self.resample(&silence)? else {
                return Ok(());
            };
            // Like stock `audioresample`, leave reporting a failed push to downstream.
            if let Err(error) = self.obj().src_pad().push(tail) {
                gst::debug!(
                    gst::CAT_RUST,
                    imp = self,
                    "final samples not taken: {error}"
                );
            }
            Ok(())
        }

        fn fail(&self, error: &glib::BoolError) {
            gst::element_imp_error!(
                self,
                gst::LibraryError::Failed,
                ("ALSA drift resampling failed: {error}")
            );
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for DriftResampler {
        const NAME: &'static str = "CerastreamDriftResampler";
        type Type = super::DriftResampler;
        type ParentType = gst_base::BaseTransform;
    }

    impl ObjectImpl for DriftResampler {}
    impl GstObjectImpl for DriftResampler {}

    impl ElementImpl for DriftResampler {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
                gst::subclass::ElementMetadata::new(
                    "CeraLive drift resampler",
                    "Filter/Converter/Audio",
                    "Follows small input rate changes without losing samples",
                    "CeraLive",
                )
            });
            Some(&METADATA)
        }

        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
                let template = |name, direction, rate: glib::SendValue| {
                    let caps = gst::Caps::builder("audio/x-raw")
                        .field("format", "F32LE")
                        .field("layout", "interleaved")
                        .field("channels", 2i32)
                        .field("rate", rate)
                        .build();
                    gst::PadTemplate::new(name, direction, gst::PadPresence::Always, &caps)
                        .expect("static pad template")
                };
                vec![
                    template("sink", gst::PadDirection::Sink, input_rates()),
                    template("src", gst::PadDirection::Src, PROGRAM_RATE.to_send_value()),
                ]
            });
            &TEMPLATES
        }
    }

    impl BaseTransformImpl for DriftResampler {
        const MODE: BaseTransformMode = BaseTransformMode::NeverInPlace;
        const PASSTHROUGH_ON_SAME_CAPS: bool = false;
        const TRANSFORM_IP_ON_PASSTHROUGH: bool = false;

        fn start(&self) -> Result<(), gst::ErrorMessage> {
            // Live pipelines ask for latency before the first buffer arrives.
            self.restart()
                .map_err(|error| gst::error_msg!(gst::LibraryError::Init, ["{error}"]))
        }

        fn stop(&self) -> Result<(), gst::ErrorMessage> {
            *self.state.lock() = None;
            Ok(())
        }

        fn transform_caps(
            &self,
            direction: gst::PadDirection,
            caps: &gst::Caps,
            filter: Option<&gst::Caps>,
        ) -> Option<gst::Caps> {
            let mut other = caps.clone();
            let rate = if direction == gst::PadDirection::Sink {
                PROGRAM_RATE.to_send_value()
            } else {
                input_rates()
            };
            for structure in other.make_mut().iter_mut() {
                structure.set("rate", rate.clone());
            }
            Some(match filter {
                Some(filter) => filter.intersect_with_mode(&other, gst::CapsIntersectMode::First),
                None => other,
            })
        }

        /// The pad templates fix everything but the rate, so new CAPS are only an update.
        fn set_caps(&self, input: &gst::Caps, _: &gst::Caps) -> Result<(), gst::LoggableError> {
            let rate = input.structure(0).and_then(|s| s.get::<i32>("rate").ok());
            let rate = rate.ok_or_else(|| gst::loggable_error!(gst::CAT_RUST, "no input rate"))?;
            let mut state = self.state.lock();
            let resampler = state
                .as_mut()
                .ok_or_else(|| gst::loggable_error!(gst::CAT_RUST, "stopped"))?;
            Ok(resampler.set_rate(rate)?)
        }

        fn query(&self, direction: gst::PadDirection, query: &mut gst::QueryRef) -> bool {
            if !BaseTransformImplExt::parent_query(self, direction, query) {
                return false;
            }
            if let (gst::PadDirection::Src, gst::QueryViewMut::Latency(query)) =
                (direction, query.view_mut())
            {
                let own = self.state.lock().as_mut().and_then(|resampler| {
                    gst::ClockTime::SECOND.mul_div_ceil(
                        u64::try_from(resampler.latency_frames()).ok()?,
                        u64::try_from(resampler.rate()).ok()?,
                    )
                });
                let own = own.unwrap_or_default();
                let (live, min, max) = query.result();
                query.set(live, min + own, max.map(|max| max + own));
            }
            true
        }

        fn sink_event(&self, event: gst::Event) -> bool {
            let ready = match event.view() {
                gst::EventView::Eos(_) => self.drain(),
                gst::EventView::FlushStop(_) | gst::EventView::Segment(_) => self.restart(),
                _ => Ok(()),
            };
            if let Err(error) = ready {
                self.fail(&error);
            }
            self.parent_sink_event(event)
        }

        fn submit_input_buffer(
            &self,
            is_discont: bool,
            buffer: gst::Buffer,
        ) -> Result<gst::FlowSuccess, gst::FlowError> {
            // `is_discont` stays set until the first output, so it would restart
            // the filter again after a short first buffer. The first resampler also
            // marks DISCONT when driver timestamps wander, without missing input,
            // so deliver the held samples before starting again.
            if buffer.flags().contains(gst::BufferFlags::DISCONT) {
                self.drain()
                    .and_then(|()| self.restart())
                    .map_err(|error| {
                        self.fail(&error);
                        gst::FlowError::Error
                    })?;
            }
            self.parent_submit_input_buffer(is_discont, buffer)
        }

        fn generate_output(&self) -> Result<GenerateOutputSuccess, gst::FlowError> {
            let Some(input) = self.take_queued_buffer() else {
                return Ok(GenerateOutputSuccess::NoOutput);
            };
            match self.resample(&input) {
                Ok(Some(output)) => Ok(GenerateOutputSuccess::Buffer(output)),
                Ok(None) => Ok(GenerateOutputSuccess::NoOutput),
                Err(error) => {
                    self.fail(&error);
                    Err(gst::FlowError::Error)
                }
            }
        }
    }
}
