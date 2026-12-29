//! Owning wrapper for one native `GstAudioResampler`: all unsafe code of the
//! ALSA drift adapter lives here.

use std::ptr::NonNull;

use gstreamer as gst;
use gstreamer::glib::{self, prelude::*, translate::*};
use gstreamer_audio::ffi;

pub(super) const PROGRAM_RATE: i32 = 48_000;
/// Interleaved stereo F32LE.
pub(super) const FRAME_BYTES: usize = 8;

// At exactly equal rates the native resampler stops filtering and copies its
// first tap, which moves the waveform by about 32 frames. Rates are therefore
// passed in 1/5000 Hz, and 48000 runs one part in 240 million slow, so the same
// filter stays in use. The native code multiplies the phase, a signed int, by
// eight, and frame counts by the rate in `size_t`.
const RATE_SCALE: i32 = 5_000;
const OUTPUT_RATE: i32 = PROGRAM_RATE * RATE_SCALE;
const _: () = assert!(OUTPUT_RATE <= i32::MAX / 8 && usize::BITS >= 64);

fn native_rate(rate: i32) -> Result<i32, glib::BoolError> {
    let scaled = rate.checked_mul(RATE_SCALE).filter(|rate| *rate > 0);
    let scaled = scaled.ok_or_else(|| glib::bool_error!("unusable input rate {rate}"))?;
    Ok(scaled - i32::from(scaled == OUTPUT_RATE))
}

fn frames(bytes: &[u8]) -> Result<usize, glib::BoolError> {
    let whole = bytes.len().is_multiple_of(FRAME_BYTES) && i32::try_from(bytes.len()).is_ok();
    let aligned = bytes.is_empty() || bytes.as_ptr().cast::<f32>().is_aligned();
    if whole && aligned {
        Ok(bytes.len() / FRAME_BYTES)
    } else {
        Err(glib::bool_error!(
            "{} bytes are not whole, aligned stereo F32 frames",
            bytes.len()
        ))
    }
}

/// The options stock `audioresample` computes for this rate, with exact phase and
/// a filter whose size does not depend on the ratio.
fn options(rate: i32) -> Result<gst::Structure, glib::BoolError> {
    // SAFETY (FFI): A plain type registration that returns a valid GType.
    let mode = unsafe { from_glib(ffi::gst_audio_resampler_filter_mode_get_type()) };
    let mode = glib::EnumClass::with_type(mode)
        .and_then(|class| class.to_value(ffi::GST_AUDIO_RESAMPLER_FILTER_MODE_INTERPOLATED))
        .ok_or_else(|| glib::bool_error!("no interpolated resampler filter"))?;
    let exact = 0f64.to_value();
    let options = gst::Structure::new_empty("resampler-options");
    // SAFETY (FFI): `options` is exclusively owned and outlives every call. The
    // names are NUL-terminated constants, and each value is copied.
    unsafe {
        ffi::gst_audio_resampler_options_set_quality(
            ffi::GST_AUDIO_RESAMPLER_METHOD_KAISER,
            ffi::GST_AUDIO_RESAMPLER_QUALITY_DEFAULT.unsigned_abs(),
            rate,
            PROGRAM_RATE,
            options.as_mut_ptr(),
        );
        for (name, value) in [
            (ffi::GST_AUDIO_RESAMPLER_OPT_FILTER_MODE, &mode),
            (ffi::GST_AUDIO_RESAMPLER_OPT_MAX_PHASE_ERROR, &exact),
        ] {
            gst::ffi::gst_structure_set_value(
                options.as_mut_ptr(),
                name.as_ptr().cast(),
                value.to_glib_none().0,
            );
        }
    }
    Ok(options)
}

pub(super) struct Resampler {
    native: NonNull<ffi::GstAudioResampler>,
    rate: i32,
}

// SAFETY (Send): The native object is plain heap memory without thread affinity.
// This value is its only owner, and every native call takes `&mut self`.
unsafe impl Send for Resampler {}

impl Resampler {
    pub(super) fn new(rate: i32) -> Result<Self, glib::BoolError> {
        let input_rate = native_rate(rate)?;
        let options = options(rate)?;
        // SAFETY (FFI): The options outlive the call, which copies them. The caller
        // owns the returned object.
        let native = unsafe {
            ffi::gst_audio_resampler_new(
                ffi::GST_AUDIO_RESAMPLER_METHOD_KAISER,
                ffi::GST_AUDIO_RESAMPLER_FLAG_VARIABLE_RATE,
                ffi::GST_AUDIO_FORMAT_F32LE,
                2,
                input_rate,
                OUTPUT_RATE,
                options.as_mut_ptr(),
            )
        };
        let native =
            NonNull::new(native).ok_or_else(|| glib::bool_error!("no native resampler"))?;
        Ok(Self { native, rate })
    }

    pub(super) fn rate(&self) -> i32 {
        self.rate
    }

    /// Input frames the filter holds back until later input or a drain.
    pub(super) fn latency_frames(&mut self) -> usize {
        // SAFETY (FFI): Exclusive access to a live resampler.
        unsafe { ffi::gst_audio_resampler_get_max_latency(self.native.as_ptr()) }
    }

    /// Change the ratio and keep the sample history and its exact phase.
    pub(super) fn set_rate(&mut self, rate: i32) -> Result<(), glib::BoolError> {
        let input_rate = native_rate(rate)?;
        let options = options(rate)?;
        // SAFETY (FFI): Exclusive access to a live resampler. The options outlive
        // the call, which copies them.
        let updated = unsafe {
            ffi::gst_audio_resampler_update(
                self.native.as_ptr(),
                input_rate,
                OUTPUT_RATE,
                options.as_mut_ptr(),
            )
        };
        if updated == glib::ffi::GFALSE {
            return Err(glib::bool_error!("native resampler refused rate {rate}"));
        }
        self.rate = rate;
        Ok(())
    }

    /// Bytes the next `process` call must provide for this input.
    pub(super) fn output_size(&mut self, input: &[u8]) -> Result<usize, glib::BoolError> {
        let input = frames(input)?;
        // SAFETY (FFI): Exclusive access to a live resampler; no buffer is passed.
        let output =
            unsafe { ffi::gst_audio_resampler_get_out_frames(self.native.as_ptr(), input) };
        output
            .checked_mul(FRAME_BYTES)
            .ok_or_else(|| glib::bool_error!("resampler output size overflow"))
    }

    pub(super) fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<(), glib::BoolError> {
        if output.len() != self.output_size(input)? {
            return Err(glib::bool_error!("resampler output has the wrong size"));
        }
        let (input_frames, output_frames) = (frames(input)?, frames(output)?);
        let mut input = [input.as_ptr().cast_mut().cast()];
        let mut output = [output.as_mut_ptr().cast()];
        // SAFETY (FFI): Exclusive access to a live resampler. Interleaved audio
        // uses one block per side. Both are aligned, hold the stated whole frames
        // and outlive the call; the input is only read, then copied into the
        // history. The output length is what the resampler can produce now.
        unsafe {
            ffi::gst_audio_resampler_resample(
                self.native.as_ptr(),
                input.as_mut_ptr(),
                input_frames,
                output.as_mut_ptr(),
                output_frames,
            );
        }
        Ok(())
    }
}

impl Drop for Resampler {
    fn drop(&mut self) {
        // SAFETY (FFI): The only owner frees its live resampler exactly once.
        unsafe { ffi::gst_audio_resampler_free(self.native.as_ptr()) }
    }
}
