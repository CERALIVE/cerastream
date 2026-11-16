//! Original native skew-slaving characterization, with fake hardware reads.

use std::sync::OnceLock;

use gst::glib;
use gst_audio::subclass::prelude::*;
use gstreamer as gst;
use gstreamer_audio as gst_audio;
use gstreamer_base::subclass::base_src::CreateSuccess;
use gstreamer_base::subclass::prelude::*;
use parking_lot::{Condvar, Mutex};

use super::source::{RATE, WRAP};

#[derive(Default)]
struct ReadState {
    permits: u32,
    next_permits: u32,
    stopped: bool,
    frames: u64,
}

#[derive(Default)]
pub struct SkewSource {
    state: Mutex<ReadState>,
    ready: Condvar,
    pub clock: OnceLock<gstreamer_check::TestClock>,
    pub ppm: OnceLock<i32>,
}

#[glib::object_subclass]
impl ObjectSubclass for SkewSource {
    const NAME: &'static str = "CerastreamSkewAudioSource";
    type Type = Source;
    type ParentType = gst_audio::AudioSrc;
}

impl ObjectImpl for SkewSource {}
impl GstObjectImpl for SkewSource {}
impl ElementImpl for SkewSource {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static META: OnceLock<gst::subclass::ElementMetadata> = OnceLock::new();
        Some(META.get_or_init(|| {
            gst::subclass::ElementMetadata::new(
                "Skewed capture fixture",
                "Source/Audio",
                "Deterministic capture clock",
                "CeraLive",
            )
        }))
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PADS: OnceLock<Vec<gst::PadTemplate>> = OnceLock::new();
        PADS.get_or_init(|| {
            vec![gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &format!("audio/x-raw,format=F32LE,layout=interleaved,rate={RATE},channels=2")
                    .parse::<gst::Caps>()
                    .unwrap(),
            )
            .unwrap()]
        })
    }
}
impl BaseSrcImpl for SkewSource {
    fn create(
        &self,
        offset: u64,
        buffer: Option<&mut gst::BufferRef>,
        length: u32,
    ) -> Result<CreateSuccess, gst::FlowError> {
        {
            let mut state = self.state.lock();
            let permits = state.next_permits;
            state.permits += permits;
        }
        self.ready.notify_one();
        let result = self.parent_create(offset, buffer, length)?;
        let CreateSuccess::NewBuffer(buffer) = &result else {
            panic!("GstAudioBaseSrc returns one newly allocated buffer");
        };
        let nominal =
            gst::ClockTime::from_nseconds(buffer.offset() * 1_000_000_000 / u64::from(RATE));
        // Skew slaving can skip the next segment. Grant that read too.
        self.state.lock().next_permits = 1 + u32::from(buffer.pts().unwrap() != nominal);
        Ok(result)
    }
}
impl AudioBaseSrcImpl for SkewSource {}
impl AudioSrcImpl for SkewSource {
    fn open(&self) -> Result<(), gst::LoggableError> {
        Ok(())
    }

    fn close(&self) -> Result<(), gst::LoggableError> {
        Ok(())
    }

    fn prepare(&self, spec: &mut gst_audio::AudioRingBufferSpec) -> Result<(), gst::LoggableError> {
        let bytes_per_frame = spec.audio_info().bpf();
        let frames = u64::from(RATE) * spec.latency_time() / 1_000_000;
        spec.set_segsize(i32::try_from(frames * u64::from(bytes_per_frame)).unwrap());
        spec.set_segtotal(i32::try_from(spec.buffer_time() / spec.latency_time()).unwrap());
        *self.state.lock() = ReadState {
            next_permits: 1,
            ..ReadState::default()
        };
        Ok(())
    }

    fn unprepare(&self) -> Result<(), gst::LoggableError> {
        Ok(())
    }

    fn delay(&self) -> u32 {
        0
    }

    fn read(&self, data: &mut [u8]) -> Result<(u32, Option<gst::ClockTime>), gst::LoggableError> {
        let mut state = self.state.lock();
        while state.permits == 0 && !state.stopped {
            self.ready.wait(&mut state);
        }
        if state.stopped {
            return Err(gst::loggable_error!(gst::CAT_RUST, "capture stopped"));
        }
        state.permits -= 1;
        for bytes in data.as_chunks_mut::<8>().0 {
            let phase = std::f64::consts::TAU
                * u32::try_from(state.frames % u64::from(WRAP)).unwrap() as f64
                / f64::from(WRAP);
            let (sine, cosine) = phase.sin_cos();
            bytes[..4].copy_from_slice(&(cosine as f32).to_le_bytes());
            bytes[4..].copy_from_slice(&(sine as f32).to_le_bytes());
            state.frames += 1;
        }
        let frequency = u64::try_from(1_000_000 + self.ppm.get().unwrap()).unwrap();
        let now = state.frames * 1_000_000_000 / u64::from(RATE) * 1_000_000 / frequency;
        drop(state);
        self.clock
            .get()
            .unwrap()
            .set_time(gst::ClockTime::from_nseconds(now));
        Ok((u32::try_from(data.len()).unwrap(), None))
    }

    fn reset(&self) {
        self.state.lock().stopped = true;
        self.ready.notify_one();
    }
}

glib::wrapper! {
    pub struct Source(ObjectSubclass<SkewSource>)
        @extends gst_audio::AudioSrc, gst_audio::AudioBaseSrc,
        gstreamer_base::BaseSrc, gst::Element, gst::Object;
}

pub fn source(ppm: i32, clock: &gstreamer_check::TestClock) -> Source {
    let source: Source = glib::Object::builder()
        .property("provide-clock", false)
        .property("buffer-time", 200_000i64)
        .property("latency-time", 100_000i64)
        .build();
    source.imp().clock.set(clock.clone()).unwrap();
    source.imp().ppm.set(ppm).unwrap();
    source
}
