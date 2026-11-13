//! The OPTIONAL preview-encoder capability a platform may publish, and the
//! complete property contract that comes with it.
//!
//! The preview branch (`cerastream-core::preview`) encodes a downscaled 640×360
//! copy of the tapped video. Its encoder is software `x264enc` by default — cheap
//! and portable — and a board with a hardware encode session to spare may publish
//! a [`PreviewEncoderSpec`] instead. The descriptor is COMPLETE on purpose: a
//! consumer that knows the factory name alone still has to guess how to set the
//! bitrate, how keyframes are spelled, who repeats the parameter sets, and what
//! the encoder will accept on its sink pad. Each of those is a field here.
//!
//! Data only — no GStreamer element is instantiated, the same guarantee
//! [`crate::types`] carries. Selection happens at exactly one site,
//! [`crate::preview_encoder_for`]; generic preview/config/IPC modules never name
//! a platform, which is what makes granting a board hardware preview a
//! profile-descriptor-only change (enforced by
//! `tests/preview_selection_layout.rs`).

use crate::types::{BitrateUnit, Codec};

/// How the preview branch addresses a preview encoder's runtime bitrate.
///
/// The program path's [`crate::BitrateProperty`] idiom minus its
/// `venc_bps`/`venc_kbps` element-instance handle: the preview encoder is reached
/// by the preview leg's own `preview_enc` name, so what is left to declare is the
/// GObject property, its unit, and the scale from bits/second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewBitrateProperty {
    /// The GObject property a bitrate write targets — `bitrate` on most
    /// encoders, `bps` on RK3588's `mpp*`. Writing the wrong name silently
    /// no-ops rate control (GLib raises `g_object_set_is_valid_property`).
    pub property: &'static str,
    /// Unit the property value is interpreted in.
    pub unit: BitrateUnit,
    /// Divisor taking a bits/second target to `unit`: `1` for bits/second,
    /// `1000` for kilobits/second. Callers hold bitrates in bits/second, so this
    /// is the field that stops a 1000x-off write.
    pub scale_divisor: u32,
}

impl PreviewBitrateProperty {
    /// The value to write to [`Self::property`] for a `bits_per_second` target.
    ///
    /// # Panics
    ///
    /// Panics if `scale_divisor` is zero. Every declared capability is checked
    /// for a unit-consistent, non-zero divisor by the conformance test in
    /// `tests/preview_encoder_boundary.rs`.
    #[must_use]
    pub const fn value_for(&self, bits_per_second: u32) -> u32 {
        bits_per_second / self.scale_divisor
    }
}

/// Unit a preview encoder's keyframe-interval property is expressed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyframeIntervalUnit {
    /// Frames (`x264enc key-int-max`, `mpp* gop`, `qsv* gop-size`).
    Frames,
    /// Milliseconds.
    Milliseconds,
}

/// Who guarantees a preview consumer that joins mid-stream sees SPS/PPS.
///
/// Preview clients attach at arbitrary times, so this is not a detail: without
/// in-band parameter sets the WebCodecs config derivation never fires and the MSE
/// muxer emits nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderEmission {
    /// The encoder repeats the parameter sets in-band ahead of every keyframe by
    /// itself.
    EncoderRepeatsPerKeyframe,
    /// The encoder emits parameter sets once; the preview branch's
    /// `h264parse config-interval=-1` is what makes them repeat.
    ParserRepeatsHeaders,
}

/// A preview encoder's keyframe and header-emission contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewKeyframeContract {
    /// GObject property carrying the keyframe interval.
    pub interval_property: &'static str,
    /// Unit [`Self::interval_property`] is expressed in.
    pub interval_unit: KeyframeIntervalUnit,
    /// How parameter sets reach a late-joining consumer.
    pub headers: HeaderEmission,
}

/// Where a preview encoder takes its output dimensions from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewDimensionSource {
    /// From the sink caps — an upstream `videoscale` plus capsfilter carries the
    /// downscale target in. The preview branch's own shape.
    SinkCaps,
    /// From width/height GObject properties on the encoder (in-encoder scaling),
    /// which the branch must set instead of relying on an upstream scaler.
    EncoderProperties {
        /// Property carrying the output width.
        width_property: &'static str,
        /// Property carrying the output height.
        height_property: &'static str,
    },
}

/// What the preview branch must put on the encoder's sink caps for framerate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewFramerateHandling {
    /// The encoder takes whatever framerate the tapped feed carries; the preview
    /// capsfilter names width and height only.
    InheritUpstream,
    /// The encoder needs a fixed framerate on its sink caps, so the preview
    /// capsfilter must pin one.
    RequiresFixed,
}

/// The raw-video constraints a preview encoder places on the downscaled feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewCapsContract {
    /// Raw pixel format the encoder input accepts (the `format=` of a
    /// `video/x-raw` caps).
    pub input_format: &'static str,
    /// Where the encoder's output dimensions come from.
    pub dimensions: PreviewDimensionSource,
    /// Framerate handling on the encoder's sink caps.
    pub framerate: PreviewFramerateHandling,
    /// Width and height must both be a multiple of this.
    pub dimension_alignment: u32,
}

/// A platform's preview encoder plus the complete contract for driving it.
///
/// Parallel to [`crate::EncoderSpec`] (the program path's descriptor) and
/// deliberately separate: the preview branch has its own bitrate budget, its own
/// keyframe cadence, and its own downscaled input, so sharing one struct would
/// mean one of the two paths reading fields that do not apply to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewEncoderSpec {
    /// GStreamer encoder factory name, e.g. `mpph264enc`.
    pub element: &'static str,
    /// GStreamer scaler factory preparing the preview encoder's input.
    pub scaler: &'static str,
    /// Codec produced by this element.
    pub codec: Codec,
    /// Runtime bitrate property, unit, and scale.
    pub bitrate: PreviewBitrateProperty,
    /// Keyframe interval property plus header-emission behaviour.
    pub keyframe: PreviewKeyframeContract,
    /// Sink-caps constraints for the downscaled preview feed.
    pub caps: PreviewCapsContract,
    /// Static `(property, value)` pairs the branch sets on the element.
    pub static_properties: &'static [(&'static str, &'static str)],
}

impl PreviewEncoderSpec {
    /// Whether a static `(name, value)` property pair is present.
    #[must_use]
    pub fn has_property(&self, name: &str, value: &str) -> bool {
        self.static_properties
            .iter()
            .any(|&(n, v)| n == name && v == value)
    }
}
