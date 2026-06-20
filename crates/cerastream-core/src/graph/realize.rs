//! Realize a [`GraphSpec`] into a live `gst::Pipeline` element-by-element — never
//! `gst_parse_launch`. The realized graph exposes its load-bearing elements by
//! [`Role`] through typed handles ([`EncoderHandle`], [`OverlayHandle`],
//! [`ProgramSinkHandle`], [`DelayHandle`]).

use std::str::FromStr;

use gstreamer as gst;
use gstreamer::prelude::*;

use super::error::GraphError;
use super::signature::infer_role;
use super::spec::{GraphSpec, Role};

/// A realized pipeline plus a role → concrete `gst::Element` index.
pub struct RealizedGraph {
    pipeline: gst::Pipeline,
    elements: Vec<gst::Element>,
    roles: Vec<(Role, usize)>,
}

impl RealizedGraph {
    /// Build the pipeline. Properties are applied the same way `gst_parse` would
    /// (`set_property_from_str` / `gst::Caps::from_str`), but construction is
    /// fully programmatic.
    ///
    /// # Errors
    /// [`GraphError::MissingElement`] if a factory is not installed,
    /// [`GraphError::ElementBuild`]/[`GraphError::Caps`]/[`GraphError::Link`] on
    /// build/caps/link failure.
    pub fn realize(spec: &GraphSpec) -> Result<Self, GraphError> {
        let pipeline = gst::Pipeline::new();
        let mut elements: Vec<gst::Element> = Vec::with_capacity(spec.elements.len());

        for e in &spec.elements {
            if gst::ElementFactory::find(&e.factory).is_none() {
                return Err(GraphError::MissingElement(e.factory.clone()));
            }
            let mut builder = gst::ElementFactory::make(&e.factory);
            if let Some(name) = &e.name {
                builder = builder.name(name.as_str());
            }
            let element = builder.build().map_err(|source| GraphError::ElementBuild {
                factory: e.factory.clone(),
                source,
            })?;

            for (key, value) in &e.props {
                if key == "caps" {
                    let caps = gst::Caps::from_str(value).map_err(|source| GraphError::Caps {
                        caps: value.clone(),
                        source,
                    })?;
                    element.set_property("caps", &caps);
                } else {
                    element.set_property_from_str(key, value);
                }
            }

            pipeline
                .add(&element)
                .map_err(|source| GraphError::ElementBuild {
                    factory: e.factory.clone(),
                    source,
                })?;
            elements.push(element);
        }

        for link in &spec.links {
            let from = elements
                .get(link.from)
                .ok_or(GraphError::InvalidLinkIndex {
                    index: link.from,
                    len: elements.len(),
                })?;
            let to = elements.get(link.to).ok_or(GraphError::InvalidLinkIndex {
                index: link.to,
                len: elements.len(),
            })?;
            from.link(to).map_err(|source| GraphError::Link {
                from: from.name().to_string(),
                to: to.name().to_string(),
                source,
            })?;
        }

        let roles = spec
            .elements
            .iter()
            .enumerate()
            .filter_map(|(i, e)| infer_role(&e.factory, e.name.as_deref()).map(|r| (r, i)))
            .collect();

        Ok(Self {
            pipeline,
            elements,
            roles,
        })
    }

    #[must_use]
    pub fn pipeline(&self) -> &gst::Pipeline {
        &self.pipeline
    }

    fn role_element(&self, role: Role) -> Option<&gst::Element> {
        self.roles
            .iter()
            .find(|(r, _)| *r == role)
            .map(|(_, i)| &self.elements[*i])
    }

    /// The video encoder handle (`bitrate` updates) — the bitrate controller's
    /// only touchpoint on the graph.
    #[must_use]
    pub fn encoder(&self) -> Option<EncoderHandle<'_>> {
        self.role_element(Role::Encoder).map(EncoderHandle)
    }

    #[must_use]
    pub fn overlay(&self) -> Option<OverlayHandle<'_>> {
        self.role_element(Role::Overlay).map(OverlayHandle)
    }

    /// The program output sink the transport drains.
    #[must_use]
    pub fn program_sink(&self) -> Option<ProgramSinkHandle<'_>> {
        self.role_element(Role::ProgramSink).map(ProgramSinkHandle)
    }

    #[must_use]
    pub fn video_delay(&self) -> Option<DelayHandle<'_>> {
        self.role_element(Role::VideoDelay).map(DelayHandle)
    }

    #[must_use]
    pub fn audio_delay(&self) -> Option<DelayHandle<'_>> {
        self.role_element(Role::AudioDelay).map(DelayHandle)
    }
}

/// Typed accessor for the video encoder's runtime `bitrate` property.
pub struct EncoderHandle<'g>(&'g gst::Element);

impl EncoderHandle<'_> {
    #[must_use]
    pub fn element(&self) -> &gst::Element {
        self.0
    }

    /// Set the encoder `bitrate` property (the live dynamic-bitrate touchpoint).
    pub fn set_bitrate(&self, bitrate: u32) {
        self.0
            .set_property_from_str("bitrate", &bitrate.to_string());
    }

    /// Read the encoder `bitrate` back (used by tests and telemetry).
    #[must_use]
    pub fn bitrate(&self) -> u32 {
        self.0.property::<u32>("bitrate")
    }
}

/// Typed accessor for the on-screen stats overlay text.
pub struct OverlayHandle<'g>(&'g gst::Element);

impl OverlayHandle<'_> {
    #[must_use]
    pub fn element(&self) -> &gst::Element {
        self.0
    }

    pub fn set_text(&self, text: &str) {
        self.0.set_property("text", text);
    }
}

/// Typed accessor for the program `appsink`.
pub struct ProgramSinkHandle<'g>(&'g gst::Element);

impl ProgramSinkHandle<'_> {
    #[must_use]
    pub fn element(&self) -> &gst::Element {
        self.0
    }
}

/// Typed accessor for an A/V-sync delay `identity`.
pub struct DelayHandle<'g>(&'g gst::Element);

impl DelayHandle<'_> {
    #[must_use]
    pub fn element(&self) -> &gst::Element {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::spec::{ElementSpec, GraphSpec};

    /// A malformed spec whose link references an element index past the end of
    /// the element list must surface a typed [`GraphError::InvalidLinkIndex`]
    /// rather than panic on an out-of-bounds slice index.
    #[test]
    fn realize_rejects_out_of_bounds_link_index() {
        gstreamer::init().expect("gst init");

        let mut spec = GraphSpec::new();
        // `identity` is a gstcoreelements element — always present where gst is.
        let head = spec.push(ElementSpec::new("identity"));
        // Link the one real element to an index that does not exist.
        spec.link(head, head + 7);

        match RealizedGraph::realize(&spec) {
            Ok(_) => panic!("an out-of-bounds link index must be rejected, not realized"),
            Err(GraphError::InvalidLinkIndex { index, len }) => {
                assert_eq!(index, head + 7);
                assert_eq!(len, 1);
            }
            Err(other) => panic!("expected InvalidLinkIndex, got {other:?}"),
        }
    }
}
