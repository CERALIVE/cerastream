//! Realize a [`GraphSpec`] into a live `gst::Pipeline` element-by-element — never
//! `gst_parse_launch`. The realized graph exposes its load-bearing elements by
//! [`Role`] through typed handles ([`EncoderHandle`], [`OverlayHandle`],
//! [`ProgramSinkHandle`], [`DelayHandle`]).
//!
//! Linking is pad-aware: a link with an explicit `from_pad`/`to_pad` uses
//! [`gst::Element::link_pads`] (static pads by name AND request-pad templates
//! like `mpegtsmux sink_%d`), and links whose source element is a dynamic
//! demuxer (`decodebin`, `uridecodebin`, `flvdemux`, `tsdemux`) are DEFERRED —
//! a `pad-added` handler routes each new pad to the matching pending link by
//! pad name (flvdemux `video`/`audio`) or by inspecting the pad's caps and
//! resolving the media kind expected by the target's downstream chain
//! ([`chain_media_kind`]). The handler is dropped on [`RealizedGraph::drop`],
//! disconnecting the signal and releasing its captures — a leak-free contract
//! the corresponding test locks with a `Weak<()>` upgrade check.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;

use super::error::GraphError;
use super::properties::{apply_properties, teardown_partial, CheckedPropertyExt};
use super::signature::infer_role;
use super::spec::{GraphSpec, Link, Role};

/// GStreamer factories whose src pads only appear at runtime (after the
/// upstream stream is parsed / decoded). Every link from one of these gets
/// deferred and wired in a `pad-added` handler.
const DYNAMIC_SOURCE_FACTORIES: &[&str] = &[
    "decodebin",
    "uridecodebin",
    "decodebin3",
    "flvdemux",
    "tsdemux",
];

fn is_dynamic_source_factory(factory: &str) -> bool {
    DYNAMIC_SOURCE_FACTORIES.contains(&factory)
}

/// A realized pipeline plus a role → concrete `gst::Element` index.
pub struct RealizedGraph {
    pipeline: gst::Pipeline,
    elements: Vec<gst::Element>,
    roles: Vec<(Role, usize)>,
    /// Kept ONLY for its `Drop` side effect: dropping the vec disconnects
    /// every deferred `pad-added` signal, releasing the closure's captures.
    /// Non-test builds never read the field — the write-only warning is
    /// suppressed because the Drop is the whole contract.
    #[allow(dead_code)]
    pad_added_handlers: Vec<PadAddedHandlerBinding>,
}

impl RealizedGraph {
    /// Build the pipeline. Properties are applied the way `gst_parse` would
    /// interpret them, but CHECKED ([`super::properties::apply_properties`]) — an
    /// unknown property name or an unparseable value is a typed error rather than
    /// the panic `set_property_from_str` raises. Construction is fully
    /// programmatic. Links from dynamic-source elements are deferred: the realize
    /// call installs `pad-added` handlers, and the caller is expected to
    /// transition the pipeline to PLAYING before deferred links complete.
    ///
    /// # Errors
    /// [`GraphError::MissingElement`] if a factory is not installed,
    /// [`GraphError::ElementBuild`]/[`GraphError::Property`]/[`GraphError::Caps`]/
    /// [`GraphError::Link`] on build/property/caps/link failure. Every element
    /// already added is torn down before a failure returns.
    pub fn realize(spec: &GraphSpec) -> Result<Self, GraphError> {
        Self::realize_in(spec, gst::Pipeline::new())
    }

    /// Build into a caller-owned pipeline subclass with its own message handling.
    pub fn realize_in(spec: &GraphSpec, pipeline: gst::Pipeline) -> Result<Self, GraphError> {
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

            // Checked before the element joins the pipeline: a rejected property
            // leaves it half-configured, and a half-configured element must never
            // be reachable from a graph the caller may still try to run.
            if let Err(err) = apply_properties(&element, e) {
                teardown_partial(&pipeline, &elements);
                return Err(err);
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
            if link.from >= elements.len() {
                return Err(GraphError::InvalidLinkIndex {
                    index: link.from,
                    len: elements.len(),
                });
            }
            if link.to >= elements.len() {
                return Err(GraphError::InvalidLinkIndex {
                    index: link.to,
                    len: elements.len(),
                });
            }
        }

        let mut deferred: BTreeMap<usize, Vec<PendingDeferredLink>> = BTreeMap::new();
        let mut immediate: Vec<&Link> = Vec::new();
        for link in &spec.links {
            let from_factory = spec.elements[link.from].factory.as_str();
            if is_dynamic_source_factory(from_factory) {
                deferred
                    .entry(link.from)
                    .or_default()
                    .push(PendingDeferredLink {
                        from_pad_name: link.from_pad.clone(),
                        to: elements[link.to].clone(),
                        to_pad_name: link.to_pad.clone(),
                        expected_media: chain_media_kind(spec, link.to),
                        linked: false,
                    });
            } else {
                immediate.push(link);
            }
        }

        for link in immediate {
            link_immediate(&elements, link)?;
        }

        let mut pad_added_handlers = Vec::with_capacity(deferred.len());
        for (from_idx, pending) in deferred {
            pad_added_handlers.push(install_pad_added(elements[from_idx].clone(), pending));
        }

        let roles = spec
            .elements
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                e.role
                    .or_else(|| infer_role(&e.factory, e.name.as_deref()))
                    .map(|r| (r, i))
            })
            .collect();

        Ok(Self {
            pipeline,
            elements,
            roles,
            pad_added_handlers,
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

    /// Test-only: a `Weak<()>` upgrade check that stays alive as long as the
    /// pad-added handler is connected. Used by `pad_aware_realize` teardown
    /// tests to lock the "handler drops on RealizedGraph::drop" invariant —
    /// callers assert `Weak::upgrade()` is `Some(_)` while the graph is alive
    /// and `None` after it is dropped.
    ///
    /// Exposed as `#[doc(hidden)] pub` (rather than `#[cfg(test)]`) so
    /// integration tests (separate crates from the lib) can reach it. Not
    /// part of any supported public API.
    #[doc(hidden)]
    #[must_use]
    pub fn pad_added_marker_weak_for_test(
        &self,
        source_element_name: &str,
    ) -> Option<std::sync::Weak<()>> {
        self.pad_added_handlers
            .iter()
            .find(|h| h.element.name() == source_element_name)
            .map(|h| Arc::downgrade(&h.marker))
    }
}

/// Match rule for a single deferred link waiting on `pad-added`. When
/// [`from_pad_name`] is `Some(_)` the handler pairs the incoming pad by name
/// (flvdemux/tsdemux `video`/`audio`); otherwise it matches by inspecting the
/// pad's caps and picking a link whose target-chain media kind agrees
/// ([`chain_media_kind`]). `linked` guards against a double-fire during
/// downstream capsnego churn.
struct PendingDeferredLink {
    from_pad_name: Option<String>,
    to: gst::Element,
    to_pad_name: Option<String>,
    expected_media: MediaKind,
    linked: bool,
}

/// A live `pad-added` connection on a dynamic-source element. `Drop`
/// synchronously disconnects the signal, releasing the boxed closure — the
/// last strong reference to `marker` inside the closure is then dropped,
/// which lets tests observe the leak-free contract via `Weak::upgrade`.
struct PadAddedHandlerBinding {
    element: gst::Element,
    id: Option<glib::SignalHandlerId>,
    /// Held as a "phantom" strong ref: the closure captures a clone of the
    /// same `Arc<()>`, so this handler's `Weak::upgrade` succeeds while the
    /// closure is alive and fails once it is dropped. Non-test builds never
    /// read the field, but downgrading a `Weak` from it is how the teardown
    /// test locks the leak-free contract.
    #[allow(dead_code)]
    marker: Arc<()>,
}

impl Drop for PadAddedHandlerBinding {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.element.disconnect(id);
        }
    }
}

fn install_pad_added(
    element: gst::Element,
    pending: Vec<PendingDeferredLink>,
) -> PadAddedHandlerBinding {
    let marker = Arc::new(());
    let marker_for_closure = marker.clone();
    let state_for_closure = Arc::new(Mutex::new(pending));
    let id = element.connect_pad_added(move |_src, pad| {
        // Hold the marker alive inside the closure — dropped when the signal
        // is disconnected on RealizedGraph::drop.
        let _hold = &marker_for_closure;
        let Ok(mut pending) = state_for_closure.lock() else {
            return;
        };
        let pad_name = pad.name().to_string();
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let pad_media = caps_media_kind(&caps);

        let mut chosen: Option<usize> = None;
        for (i, p) in pending.iter().enumerate() {
            if p.linked {
                continue;
            }
            if p.from_pad_name.as_deref() == Some(pad_name.as_str()) {
                chosen = Some(i);
                break;
            }
        }
        if chosen.is_none() {
            // Second pass: pending links with no explicit pad name (decodebin).
            // Prefer a link whose target-chain expects the same media kind
            // ([`chain_media_kind`] — video branch → v_delay, audio branch →
            // a_delay); fall back to any pending link when nothing hints at
            // media (single-branch decodebin → queue → appsink).
            let mut media_match: Option<usize> = None;
            let mut any_fallback: Option<usize> = None;
            for (i, p) in pending.iter().enumerate() {
                if p.linked || p.from_pad_name.is_some() {
                    continue;
                }
                if p.expected_media != MediaKind::Unknown
                    && pad_media != MediaKind::Unknown
                    && p.expected_media == pad_media
                {
                    media_match = Some(i);
                    break;
                }
                if any_fallback.is_none() {
                    any_fallback = Some(i);
                }
            }
            chosen = media_match.or(any_fallback);
        }
        let Some(idx) = chosen else {
            return;
        };
        let entry = &mut pending[idx];
        let sink_pad = match entry.to_pad_name.as_deref() {
            Some(name) => entry
                .to
                .static_pad(name)
                .or_else(|| entry.to.request_pad_simple(name)),
            None => entry
                .to
                .compatible_pad(pad, None)
                .or_else(|| entry.to.static_pad("sink")),
        };
        let Some(sink_pad) = sink_pad else {
            return;
        };
        if pad.link(&sink_pad).is_ok() {
            entry.linked = true;
        }
    });
    PadAddedHandlerBinding {
        element,
        id: Some(id),
        marker,
    }
}

fn link_immediate(elements: &[gst::Element], link: &Link) -> Result<(), GraphError> {
    let from = &elements[link.from];
    let to = &elements[link.to];
    let result = match (link.from_pad.as_deref(), link.to_pad.as_deref()) {
        (Some(from_pad), Some(to_pad)) => from.link_pads(Some(from_pad), to, Some(to_pad)),
        (Some(from_pad), None) => from.link_pads(Some(from_pad), to, None),
        (None, Some(to_pad)) => from.link_pads(None, to, Some(to_pad)),
        (None, None) => from.link(to),
    };
    result.map_err(|source| GraphError::Link {
        from: from.name().to_string(),
        to: to.name().to_string(),
        source,
    })
}

/// The media kind of the first structure in `caps` — the heuristic every
/// pad-added handler uses to route a pad without a known name (decodebin's
/// `src_%u`) to the pending link whose target expects that media.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Video,
    Audio,
    Unknown,
}

fn caps_media_kind(caps: &gst::Caps) -> MediaKind {
    caps.structure(0)
        .map(|s| {
            let name = s.name();
            if name.starts_with("video/") {
                MediaKind::Video
            } else if name.starts_with("audio/") {
                MediaKind::Audio
            } else {
                MediaKind::Unknown
            }
        })
        .unwrap_or(MediaKind::Unknown)
}

/// BFS from `start` through the spec's forward links, returning the first
/// element that hints at a media kind — either its [`Role`]
/// (`VideoSource`/`VideoDelay`/`Overlay`/`AudioSource`/`AudioDelay`/
/// `AudioEncoder`) or its factory ([`factory_media_kind`]). The current
/// builder always tags the immediate target of a decodebin branch with a
/// media-specific `Role` (`v_delay` → `VideoDelay`, `a_delay` → `AudioDelay`),
/// so the corpus never falls through to `Unknown`.
fn chain_media_kind(spec: &GraphSpec, start: usize) -> MediaKind {
    let mut visited: HashSet<usize> = HashSet::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    queue.push_back(start);
    visited.insert(start);
    while let Some(idx) = queue.pop_front() {
        let e = &spec.elements[idx];
        match e.role {
            Some(Role::VideoSource | Role::VideoDelay | Role::Overlay) => return MediaKind::Video,
            Some(Role::AudioSource | Role::AudioDelay | Role::AudioEncoder) => {
                return MediaKind::Audio
            }
            _ => {}
        }
        if let Some(kind) = factory_media_kind(&e.factory) {
            return kind;
        }
        for link in &spec.links {
            if link.from == idx && visited.insert(link.to) {
                queue.push_back(link.to);
            }
        }
    }
    MediaKind::Unknown
}

/// Classify a GStreamer element factory as video-only, audio-only, or
/// ambiguous. Only the subset the current builder emits on video / audio legs
/// is enumerated — the intent is to let [`chain_media_kind`] resolve a
/// deferred link's media kind by looking at the first characteristic
/// downstream element, not to be an exhaustive taxonomy.
fn factory_media_kind(factory: &str) -> Option<MediaKind> {
    match factory {
        "videorate" | "videoconvert" | "videoscale" | "nvvidconv" | "vapostproc" | "mpph264enc"
        | "mpph265enc" | "nvv4l2h264enc" | "nvv4l2h265enc" | "qsvh264enc" | "qsvh265enc"
        | "x264enc" | "x265enc" | "h264parse" | "h265parse" | "jpegparse" | "jpegdec"
        | "vajpegdec" | "mppvideodec" | "mppjpegdec" | "nvv4l2decoder" | "qsvh264dec"
        | "qsvh265dec" | "videotestsrc" | "textoverlay" => Some(MediaKind::Video),
        "audioconvert" | "audiorate" | "audioresample" | "audiochannelmix" | "voaacenc"
        | "avenc_aac" | "opusenc" | "aacparse" | "opusparse" | "avdec_aac" | "volume"
        | "alsasrc" | "audiotestsrc" | "audiomixer" => Some(MediaKind::Audio),
        _ => None,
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
    pub fn set_bitrate(&self, bitrate: u32) -> Result<(), GraphError> {
        self.0
            .set_property_from_str_checked("bitrate", &bitrate.to_string())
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

    pub fn set_text(&self, text: &str) -> Result<(), GraphError> {
        self.0.set_property_checked("text", text)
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

    /// A declared role finds its element whatever that element is called: a name
    /// nobody recognized once hid the GOP probe's own sink from it.
    #[test]
    fn realize_finds_an_element_by_the_role_it_declares() {
        gstreamer::init().expect("gst init");

        let mut spec = GraphSpec::new();
        spec.push(ElementSpec::new("identity").named("not_the_sink", Role::Encoder));
        spec.push(ElementSpec::new("identity").named("any_name", Role::ProgramSink));

        let realized = RealizedGraph::realize(&spec).expect("the graph realizes");
        let sink = realized.program_sink().expect("the declared program sink");
        assert_eq!(sink.element().name(), "any_name");
    }

    /// A property the element does not take must be a typed error, not the panic
    /// `set_property_from_str` raises — and the failure must leave nothing
    /// behind, so the caller's fallback rebuild starts clean.
    #[test]
    fn realize_rejects_an_unusable_property_and_rebuilds_clean() {
        gstreamer::init().expect("gst init");

        let mut bad = GraphSpec::new();
        let head = bad.push(ElementSpec::new("identity"));
        let tail = bad.push(ElementSpec::new("identity").prop("no-such-property", "1"));
        bad.link(head, tail);

        match RealizedGraph::realize(&bad) {
            Ok(_) => panic!("a property the element cannot take must be rejected"),
            Err(GraphError::Property {
                factory, property, ..
            }) => {
                assert_eq!(factory, "identity");
                assert_eq!(property, "no-such-property");
            }
            Err(other) => panic!("expected a typed property rejection, got {other:?}"),
        }

        let mut good = GraphSpec::new();
        let head = good.push(ElementSpec::new("identity"));
        let tail = good.push(ElementSpec::new("identity").prop("silent", "true"));
        good.link(head, tail);
        let realized = RealizedGraph::realize(&good).expect("the rebuild realizes");
        assert_eq!(realized.pipeline().children().len(), 2);
    }
}
