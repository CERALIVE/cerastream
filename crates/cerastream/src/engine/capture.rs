//! Capture-source resolution (intent -> `InputKind`) and capture-leg assembly,
//! extracted from the engine facade (E5, no behavior change).

use std::str::FromStr;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use cerastream_core::graph::{self, GraphSpec, Overrides, SourceKind, VideoCodec};
use cerastream_core::sources::uvc_device_selector;
use cerastream_core::sources::{DiscoveredDevice, InputKind, SourceSpec, SRT_INGEST_DEFAULT_PORT};
use cerastream_hal::{DecoderCodec, HardwareKind};
use cerastream_ipc::error::EngineError;

use super::capture_resilience::LegReadiness;
use super::devices::{capture_family_from_caps, CaptureFamily};
use super::encode::{link, make, make_from_spec};
use super::hardware::{source_kind_from_pipeline, TEST_PATTERN_ALIASES};
use super::probe::resolve_leg_decoder;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureIntent {
    TestPattern,
    Auto,
    Explicit(SourceKind),
}

pub(crate) const AUTO_CAPTURE_ALIASES: [&str; 2] = ["usb", "auto"];

/// Reverse-map a `start.pipeline` id onto a [`CaptureIntent`]: legacy test aliases
/// stay the test program; `usb`/`auto` request auto format resolution; every other
/// id must be a known [`SourceKind`] (a garbage id is a typed reject).
pub(crate) fn capture_intent_from_pipeline(pipeline: &str) -> Result<CaptureIntent, EngineError> {
    if TEST_PATTERN_ALIASES.contains(&pipeline) {
        return Ok(CaptureIntent::TestPattern);
    }
    if AUTO_CAPTURE_ALIASES.contains(&pipeline) {
        return Ok(CaptureIntent::Auto);
    }
    Ok(CaptureIntent::Explicit(source_kind_from_pipeline(
        pipeline,
    )?))
}

/// Resolve the concrete ingest [`InputKind`] for one discovered device under a
/// capture intent (layer A codec-matched): an explicit format-specific intent wins
/// over the probed caps; an `Auto` intent resolves the family from the caps. For a
/// dual-codec `libuvch264src` device the resolved codec PREFERS the one matching
/// the requested output `video` codec so a same-codec path (passthrough or
/// same-codec transcode) is possible instead of a needless cross-codec transcode.
pub(crate) fn resolve_input_kind(
    intent: CaptureIntent,
    device: &DiscoveredDevice,
    overrides: &Overrides,
    video: VideoCodec,
) -> Result<InputKind, EngineError> {
    match intent {
        CaptureIntent::TestPattern => Err(EngineError::ParamsInvalid(
            "test-pattern intent has no discoverable capture device".to_string(),
        )),
        CaptureIntent::Auto => auto_input_kind(device, overrides, video),
        CaptureIntent::Explicit(source) => explicit_input_kind(source, device, overrides, video),
    }
}

/// Codec-matched capture selection for a dual-codec `libuvch264src` device (layer
/// A): prefer the device format matching the requested OUTPUT `video` codec when
/// the device advertises it, so a same-codec path is possible — output H.265 +
/// device offers H.265 ⇒ capture H.265; output H.264 + device offers H.264 ⇒
/// capture H.264. When the device advertises only ONE compressed codec, that one is
/// used (a genuine cross-codec transcode when it differs from the output). H.265 is
/// preferred as the fallback (least USB bandwidth), matching the auto policy.
pub(crate) fn libuvc_matched_kind(
    video: VideoCodec,
    device: &DiscoveredDevice,
    overrides: &Overrides,
) -> InputKind {
    let offers = |mt: &str| device.caps_summary.media_types.iter().any(|m| m == mt);
    let offers_h265 = offers("video/x-h265");
    let offers_h264 = offers("video/x-h264");
    let use_h265 = match video {
        VideoCodec::H265 => offers_h265,
        VideoCodec::X264 | VideoCodec::H264 => !offers_h264 && offers_h265,
    };
    if use_h265 {
        InputKind::UvcH265 {
            index: uvc_device_selector(device),
            resolution: overrides.resolution,
            framerate: overrides.framerate,
        }
    } else {
        InputKind::UvcH264 {
            index: uvc_device_selector(device),
            resolution: overrides.resolution,
            framerate: overrides.framerate,
            profile_high: false,
        }
    }
}

pub(crate) fn explicit_input_kind(
    source: SourceKind,
    device: &DiscoveredDevice,
    overrides: &Overrides,
    video: VideoCodec,
) -> Result<InputKind, EngineError> {
    let path = device.path.clone();
    let resolution = overrides.resolution;
    let framerate = overrides.framerate;
    let kind = match source {
        SourceKind::Hdmi => InputKind::HdmiV4l2 {
            device: path.unwrap_or_else(|| device.id.clone()),
        },
        SourceKind::Camlink => InputKind::Camlink { device: path },
        SourceKind::UsbMjpeg | SourceKind::V4lMjpeg => InputKind::Mjpeg {
            device: path,
            resolution,
            framerate,
        },
        // The `libuvch264` source id is the dual-codec UVC camera: pick the capture
        // codec matching the output (layer A), never a fixed H.264.
        SourceKind::LibuvcH264 => libuvc_matched_kind(video, device, overrides),
        SourceKind::UvcH265 => InputKind::UvcH265 {
            index: uvc_device_selector(device),
            resolution,
            framerate,
        },
        SourceKind::RtmpLocalhost => InputKind::RtmpLocalhost,
        SourceKind::SrtPort4000 => InputKind::SrtIngest {
            port: SRT_INGEST_DEFAULT_PORT,
        },
        SourceKind::TestPattern | SourceKind::AudioOnly | SourceKind::Decklink => {
            return Err(EngineError::ParamsInvalid(format!(
                "pipeline '{}' is not a discoverable video capture family",
                source.as_str()
            )))
        }
    };
    Ok(kind)
}

pub(crate) fn auto_input_kind(
    device: &DiscoveredDevice,
    overrides: &Overrides,
    video: VideoCodec,
) -> Result<InputKind, EngineError> {
    let path = device.path.clone();
    let resolution = overrides.resolution;
    let framerate = overrides.framerate;
    let kind = match capture_family_from_caps(&device.caps_summary) {
        // A compressed UVC family: codec-matched to the output (layer A).
        Some(CaptureFamily::UvcH265 | CaptureFamily::UvcH264) => {
            libuvc_matched_kind(video, device, overrides)
        }
        Some(CaptureFamily::Mjpeg) => InputKind::Mjpeg {
            device: path,
            resolution,
            framerate,
        },
        Some(CaptureFamily::Raw) => InputKind::Camlink { device: path },
        None => {
            return Err(EngineError::ParamsInvalid(format!(
                "device '{}' advertises no usable video capture format",
                device.id
            )))
        }
    };
    Ok(kind)
}

pub(crate) fn input_kind_decoder_codec(kind: &InputKind) -> Option<DecoderCodec> {
    match kind {
        InputKind::UvcH264 { .. } => Some(DecoderCodec::H264),
        InputKind::UvcH265 { .. } => Some(DecoderCodec::H265),
        InputKind::Mjpeg { .. } => Some(DecoderCodec::Mjpeg),
        _ => None,
    }
}

/// The clean incoming-codec token (`"h264"`/`"h265"`/`"mjpeg"`) for a compressed
/// capture leg, from the static [`input_kind_decoder_codec`] mapping. `None` for a
/// raw capture (no decode step), reported as `active_encode.input_codec`.
pub(crate) fn capture_input_codec_token(kind: &InputKind) -> Option<String> {
    input_kind_decoder_codec(kind).map(|codec| decoder_codec_token(codec).to_string())
}

pub(crate) fn decoder_codec_token(codec: DecoderCodec) -> &'static str {
    match codec {
        DecoderCodec::H264 => "h264",
        DecoderCodec::H265 => "h265",
        DecoderCodec::Mjpeg => "mjpeg",
    }
}
pub(crate) fn build_capture_leg_spec(
    kind: &InputKind,
    out_caps: &str,
    platform: HardwareKind,
) -> Result<GraphSpec, EngineError> {
    let source = SourceSpec::build(kind.clone());
    let decoder = resolve_leg_decoder(kind, platform)?;
    Ok(graph::build_capture_leg(
        &source,
        decoder.as_deref(),
        out_caps,
    ))
}

/// A realized capture leg: the `fallbackswitch` sink pad it feeds plus the leg's
/// own source-subtree elements, retained so a mid-stream teardown can bring them
/// to NULL and drop them from the pipeline on a device vanish.
pub(crate) struct RealizedCaptureLeg {
    pub sink_pad: gst::Pad,
    pub elements: Vec<gst::Element>,
}

/// Realize a linear capture-leg spec into `pipeline` and link its tail into a fresh
/// `fallbackswitch` sink pad (priority `index`). Rejects a spec carrying a
/// named/dynamic pad — the discoverable capture families are all static chains.
pub(crate) fn realize_capture_leg(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    leg: &GraphSpec,
    index: usize,
) -> Result<RealizedCaptureLeg, EngineError> {
    let mut elements: Vec<gst::Element> = Vec::with_capacity(leg.elements.len());
    for spec in &leg.elements {
        let element = make_from_spec(spec)?;
        for (key, value) in &spec.props {
            if key == "caps" {
                let parsed = gst::Caps::from_str(value)
                    .map_err(|e| EngineError::Internal(format!("leg caps '{value}': {e}")))?;
                element.set_property("caps", &parsed);
            } else {
                element.set_property_from_str(key, value);
            }
        }
        pipeline
            .add(&element)
            .map_err(|e| EngineError::Internal(format!("add capture leg element: {e}")))?;
        elements.push(element);
    }
    for edge in &leg.links {
        if edge.from_pad.is_some() || edge.to_pad.is_some() {
            return Err(EngineError::Internal(
                "capture leg spec carries a named/dynamic pad link".to_string(),
            ));
        }
        let from = elements.get(edge.from).ok_or_else(|| {
            EngineError::Internal(format!("capture leg link from {} out of range", edge.from))
        })?;
        let to = elements.get(edge.to).ok_or_else(|| {
            EngineError::Internal(format!("capture leg link to {} out of range", edge.to))
        })?;
        link(from, to)?;
    }
    let tail = elements
        .last()
        .ok_or_else(|| EngineError::Internal("empty capture leg spec".to_string()))?;
    let sink_pad = switch.request_pad_simple("sink_%u").ok_or_else(|| {
        EngineError::Internal("fallbackswitch denied a capture sink pad".to_string())
    })?;
    sink_pad.set_property("priority", u32::try_from(index).unwrap_or(u32::MAX));
    let tail_src = tail
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("capture leg tail has no src pad".to_string()))?;
    tail_src
        .link(&sink_pad)
        .map_err(|e| EngineError::Internal(format!("link capture leg into switch: {e}")))?;
    Ok(RealizedCaptureLeg { sink_pad, elements })
}

/// Pre-flight whether a capture-leg spec can produce a FRAME, bounded — the video
/// analogue of [`super::audio::probe_alsa_open`]. Realizes the leg's source chain
/// into a throwaway pipeline feeding an `appsink` and drives it to PLAYING: a
/// device with no signal (the HDMI `rk_hdmirx` repro — it negotiates caps and
/// reaches PLAYING yet emits no frames) yields no sample within the bound and is
/// reported [`LegReadiness::SignalLess`] so the caller can degrade it instead of
/// failing the whole start (or freezing the stream on it). A leg that delivers a
/// frame is [`LegReadiness::Playable`]. The probe always tears back to NULL.
pub(crate) fn probe_capture_leg_spec(
    leg: &GraphSpec,
    timeout: std::time::Duration,
) -> Result<LegReadiness, EngineError> {
    let pipeline = gst::Pipeline::new();
    let mut elements: Vec<gst::Element> = Vec::with_capacity(leg.elements.len() + 1);
    for spec in &leg.elements {
        let element = make(&spec.factory)?;
        for (key, value) in &spec.props {
            if key == "caps" {
                let parsed = gst::Caps::from_str(value)
                    .map_err(|e| EngineError::Internal(format!("probe caps '{value}': {e}")))?;
                element.set_property("caps", &parsed);
            } else {
                element.set_property_from_str(key, value);
            }
        }
        pipeline
            .add(&element)
            .map_err(|e| EngineError::Internal(format!("add probe element: {e}")))?;
        elements.push(element);
    }
    // Terminate the probe in an `appsink` so readiness is decided on an actual
    // frame, not merely the state transition: a signal-less `rk_hdmirx` v4l2src
    // negotiates its advertised caps and reaches PLAYING while producing NO
    // frames, so "reached PLAYING" alone would mis-classify a dead HDMI input as
    // playable and leave the stream frozen on it. A real frame within the bound is
    // the truthful signal.
    let appsink = gst_app::AppSink::builder()
        .sync(false)
        .max_buffers(1)
        .drop(true)
        .build();
    let sink = appsink.upcast_ref::<gst::Element>().clone();
    pipeline
        .add(&sink)
        .map_err(|e| EngineError::Internal(format!("add probe sink: {e}")))?;
    elements.push(sink);
    for edge in &leg.links {
        let from = elements.get(edge.from).ok_or_else(|| {
            EngineError::Internal(format!("probe link from {} out of range", edge.from))
        })?;
        let to = elements.get(edge.to).ok_or_else(|| {
            EngineError::Internal(format!("probe link to {} out of range", edge.to))
        })?;
        link(from, to)?;
    }
    if let (Some(tail), Some(sink)) = (
        elements.get(elements.len().wrapping_sub(2)),
        elements.last(),
    ) {
        link(tail, sink)?;
    }

    let readiness = if pipeline.set_state(gst::State::Playing).is_err() {
        LegReadiness::SignalLess
    } else {
        let sample = appsink.try_pull_sample(gst::ClockTime::from_mseconds(
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        ));
        if sample.is_some() {
            LegReadiness::Playable
        } else {
            LegReadiness::SignalLess
        }
    };
    let _ = pipeline.set_state(gst::State::Null);
    Ok(readiness)
}

pub(crate) struct CaptureLegBuild<'a> {
    pub(crate) out_caps: &'a str,
    pub(crate) intent: CaptureIntent,
    pub(crate) selected: Option<&'a str>,
    pub(crate) overrides: &'a Overrides,
    pub(crate) platform: HardwareKind,
    /// The requested output codec, so the capture codec is codec-matched (layer A).
    pub(crate) video: VideoCodec,
}

/// Resolve one device's capture-leg [`GraphSpec`] under a build context, ready to
/// probe or realize. The pre-flight probe ([`probe_capture_leg_spec`]) and the
/// real splice ([`realize_capture_leg`]) resolve the SAME spec (Todo 35).
pub(crate) fn capture_leg_spec(
    build: &CaptureLegBuild,
    device: &DiscoveredDevice,
) -> Result<GraphSpec, EngineError> {
    let intent = capture_intent_for_device(build.intent, build.selected, device);
    let kind = resolve_input_kind(intent, device, build.overrides, build.video)?;
    build_capture_leg_spec(&kind, build.out_caps, build.platform)
}

pub(crate) fn capture_intent_for_device(
    request: CaptureIntent,
    selected: Option<&str>,
    device: &DiscoveredDevice,
) -> CaptureIntent {
    match (request, selected) {
        (CaptureIntent::Explicit(_), Some(id)) if id != device.id => CaptureIntent::Auto,
        _ => request,
    }
}

/// The network ingest source of a capture intent, if any: rtmp/srt map to their
/// [`InputKind`] (and the [`SourceKind`] that names the leg); every other intent
/// is `None` (handled by the hardware/test-pattern path).
pub(crate) fn network_leg(intent: CaptureIntent) -> Option<(SourceKind, InputKind)> {
    match intent {
        CaptureIntent::Explicit(kind @ SourceKind::RtmpLocalhost) => {
            Some((kind, InputKind::RtmpLocalhost))
        }
        CaptureIntent::Explicit(kind @ SourceKind::SrtPort4000) => Some((
            kind,
            InputKind::SrtIngest {
                port: SRT_INGEST_DEFAULT_PORT,
            },
        )),
        _ => None,
    }
}
