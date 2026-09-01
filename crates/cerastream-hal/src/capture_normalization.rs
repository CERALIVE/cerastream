//! How a capture leg is reconciled to the caps the input switch shares.
//!
//! Every capture leg ends in a convert/scale/rate chain terminated by one
//! capsfilter, so all legs present identical caps to `fallbackswitch` and a
//! switch never renegotiates the shared encoder. WHICH converter and WHICH pixel
//! format that chain uses is a platform fact, and getting it wrong is not a
//! micro-optimisation — it is the difference between a 4K60 capture that keeps
//! up and one that does not:
//!
//! * a software converter pays a full-frame colour conversion on the CPU, and
//! * handing a hardware encoder anything but its native input format makes the
//!   encoder pay a SECOND full-frame conversion internally.
//!
//! Measured on a Rock 5B+ (mainline 7.1 kernel, `snps_hdmirx` at 3840x2160@59.94,
//! which offers NV16 4:2:2 and nothing else), 600-frame runs against a 59.9 fps
//! capture ceiling:
//!
//! | leg shape into `mpph264enc`                | fps  |
//! |--------------------------------------------|------|
//! | NV16 straight into the encoder             | <2.7 |
//! | software `videoconvert` → I420             | <8   |
//! | software `videoconvert` → NV12             | 14.9 |
//! | `v4l2convert` (RGA), system memory → NV12  | 29.1 |
//! | `v4l2convert` (RGA), dmabuf → NV12         | 51.3 |
//!
//! Both levers matter and neither substitutes for the other, which is why this
//! descriptor carries the converter, its io-mode properties, the source io-mode
//! that feeds it zero-copy, and the format together rather than as four
//! independently-settable knobs.

/// How a platform identifies the raw-video converter its capture legs require.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureConverter {
    /// A portable converter with one stable GStreamer factory name.
    Factory(&'static str),
    /// A V4L2 M2M endpoint selected by kernel driver and card identity. The
    /// engine resolves the GStreamer factory bound to that endpoint at boot.
    V4l2Identity {
        driver: &'static str,
        card: &'static str,
    },
    /// Prefer one V4L2 endpoint family only when it excludes the named unsafe
    /// input format, otherwise use the exact fallback endpoint.
    V4l2PreferredIdentity {
        driver: &'static str,
        preferred_card_prefix: &'static str,
        preferred_unsafe_format: V4l2Format,
        fallback_card: &'static str,
    },
}

/// V4L2 formats whose advertisement changes converter safety policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V4l2Format {
    /// Non-contiguous two-plane NV16.
    Nv16M,
}

/// The converter, memory contract, and pixel format one platform's capture legs
/// normalize through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureNormalization {
    /// The raw-video converter element the leg normalizes through.
    pub converter: CaptureConverter,
    /// Properties the converter needs to stay on its intended memory path. Empty
    /// for a software converter, which has no memory contract to state.
    pub converter_properties: &'static [(&'static str, &'static str)],
    /// The `io-mode` a v4l2 capture source must use to feed `converter`
    /// zero-copy, or `None` when the converter consumes system memory.
    pub source_io_mode: Option<&'static str>,
    /// The pixel format every leg is reconciled to — the platform encoder's
    /// native input, so the encoder never converts again behind our back.
    pub format: &'static str,
}

impl CaptureNormalization {
    /// The portable default: `videoconvert` over system memory, normalized to
    /// I420. Correct everywhere, optimal only where the encoder takes I420
    /// natively or the frames are small enough for the CPU to keep up.
    pub const SOFTWARE_I420: Self = Self {
        converter: CaptureConverter::Factory("videoconvert"),
        converter_properties: &[],
        source_io_mode: None,
        format: "I420",
    };

    /// `true` when the leg hands the encoder its native format out of a
    /// dmabuf-capable converter, i.e. when the encoder can import the buffer
    /// as-is. Callers use this to decide whether an extra allocating element in
    /// front of the encoder would do any work — see the program MPP tap.
    #[must_use]
    pub const fn feeds_encoder_natively(&self) -> bool {
        self.source_io_mode.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_software_default_states_no_memory_contract() {
        // Given the portable default, When it is inspected, Then it declares
        // neither converter properties nor a source io-mode — a software
        // converter consumes whatever memory it is handed.
        let n = CaptureNormalization::SOFTWARE_I420;
        assert!(n.converter_properties.is_empty());
        assert_eq!(n.source_io_mode, None);
        assert!(!n.feeds_encoder_natively());
    }
}
