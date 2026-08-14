//! The switch normalization a capture leg is built against.
//!
//! `fallbackswitch` requires every leg to present identical caps, so each leg
//! ends in convert → scale → rate → capsfilter. This type carries WHICH
//! converter that chain uses, on which memory path, and to which caps. The
//! values are opaque here on purpose: the platform half of the decision lives in
//! `cerastream-hal` (`CaptureNormalization`), and this crate never names a board
//! or a vendor element.

use super::spec::{ElementSpec, GraphSpec};

/// The converter, memory contract, and shared output caps one capture leg is
/// reconciled to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegNormalization<'a> {
    /// The raw-video converter element the leg normalizes through.
    pub converter: &'a str,
    /// Properties the converter needs to stay on its intended memory path.
    pub converter_properties: &'a [(&'a str, &'a str)],
    /// The `io-mode` a v4l2 capture source must use to feed `converter`
    /// zero-copy, or `None` when the converter consumes system memory.
    pub source_io_mode: Option<&'a str>,
    /// The caps every leg on this switch shares.
    pub out_caps: &'a str,
}

impl<'a> LegNormalization<'a> {
    /// The portable software normalization: `videoconvert` over system memory.
    #[must_use]
    pub const fn software(out_caps: &'a str) -> Self {
        Self {
            converter: "videoconvert",
            converter_properties: &[],
            source_io_mode: None,
            out_caps,
        }
    }

    #[must_use]
    pub(crate) fn converter_element(&self) -> ElementSpec {
        self.converter_properties
            .iter()
            .fold(ElementSpec::new(self.converter), |element, (key, value)| {
                element.prop(key, (*value).to_string())
            })
    }

    /// Stamp this normalization's `io-mode` on every `v4l2src` in `g`.
    ///
    /// The property lives on the SOURCE but the requirement comes from the
    /// converter downstream: `v4l2convert output-io-mode=dmabuf-import` can only
    /// import what the source exported, and a source left on the default `mmap`
    /// silently costs a system-memory copy per frame (measured 29.1 vs 51.3 fps
    /// at 3840x2160@59.94). Matched by factory rather than by role because a
    /// source subtree may carry more than one capture element.
    pub(crate) fn stamp_source_io_mode(&self, g: &mut GraphSpec) {
        let Some(io_mode) = self.source_io_mode else {
            return;
        };
        for element in &mut g.elements {
            if element.factory == "v4l2src" {
                element
                    .props
                    .push(("io-mode".to_string(), io_mode.to_string()));
            }
        }
    }
}
